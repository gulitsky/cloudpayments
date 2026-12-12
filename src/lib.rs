//! Клиент CloudPayments: ссылка на оплату заказа с подпиской, поиск и
//! отмена подписок, проверка подписи уведомлений.
//!
//! Запросы — JSON с HTTP Basic Auth (Public ID и API Secret), ответ — объект
//! с `Success`, `Message` и `Model`.
//! Источник: <https://developers.cloudpayments.ru/#api>
//!
//! ```no_run
//! use cloudpayments::{Client, Order, Recurrent};
//!
//! # async fn run() -> Result<(), cloudpayments::Error> {
//! let client = Client::new("pk_...", "api-secret")?;
//! let url = client
//!     .create_order(&Order {
//!         amount_kopecks: 949_000,
//!         description: "Подписка на год".into(),
//!         account_id: Some("user-42".into()),
//!         recurrent: Some(Recurrent { months: 12 }),
//!         ..Order::default()
//!     })
//!     .await?;
//! println!("оплата: {url}");
//! # Ok(())
//! # }
//! ```

use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use hmac::{Hmac, KeyInit, Mac};
use jiff::civil::DateTime;
use reqwest::StatusCode;
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use sha2::Sha256;
use url::Url;

/// Источник страницы оплаты заказа: ссылка из [`Client::create_order`]
/// ведёт на него, и форма, уходящая туда редиректом, разрешает его в
/// `form-action`.
pub const ORDERS_ORIGIN: &str = "https://orders.cloudpayments.ru";

const API_URL: &str = "https://api.cloudpayments.ru";

/// Предел ответа API: список подписок одного пользователя, а не выгрузка.
const MAX_RESPONSE_BYTES: usize = 1 << 20;

const TIMEOUT: Duration = Duration::from_secs(30);

/// Заказ на оплату.
#[derive(Debug, Default)]
pub struct Order {
    /// Сумма в копейках, валюта — рубли.
    pub amount_kopecks: u64,
    /// Назначение платежа.
    pub description: String,
    /// Почта плательщика.
    pub email: Option<String>,
    /// Наш номер заказа: по нему уведомление Pay о первой оплате находит
    /// заказ.
    pub invoice_id: Option<String>,
    /// Наш идентификатор пользователя: его несут подписка, её списания и
    /// уведомления Recurrent, по нему же ищутся подписки.
    pub account_id: Option<String>,
    /// Куда вернуть плательщика после успешной оплаты.
    pub success_redirect_url: Option<Url>,
    /// Куда вернуть плательщика после неудачной оплаты.
    pub fail_redirect_url: Option<Url>,
    /// Списывать повторно; `None` — разовая оплата.
    pub recurrent: Option<Recurrent>,
}

/// Период подписки: раз в `months` месяцев.
#[derive(Debug, Clone, Copy)]
pub struct Recurrent {
    /// Число месяцев между списаниями: 1 — ежемесячно, 12 — ежегодно.
    pub months: u32,
}

/// Подписка на регулярные списания.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Subscription {
    /// Идентификатор подписки в CloudPayments: `sc_…`.
    #[serde(rename = "Id")]
    pub id: String,
    /// Состояние подписки.
    pub status: SubscriptionStatus,
    /// Рубли дробью; `None` — CloudPayments прислал `null`.
    #[serde(default)]
    pub amount: Option<f64>,
    /// Раз в `period` интервалов `interval`: `Month` и 12 у годовой.
    #[serde(default)]
    pub interval: Option<String>,
    /// Число интервалов между списаниями.
    #[serde(default)]
    pub period: Option<u32>,
    /// Первое списание по подписке в UTC: «2021-11-03T21:00:00». Дата
    /// с зоной переводится в UTC, неразборчивая — `None`: одна странная
    /// подписка не должна мешать отменить остальные.
    #[serde(rename = "StartDateIso", default, deserialize_with = "utc_datetime")]
    pub start_date: Option<DateTime>,
}

fn utc_datetime<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<DateTime>, D::Error> {
    let Some(text) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    Ok(text
        .parse::<jiff::Timestamp>()
        .map(|t| jiff::tz::Offset::UTC.to_datetime(t))
        .or_else(|_| text.parse::<DateTime>())
        .ok())
}

/// Состояние подписки.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub enum SubscriptionStatus {
    /// После создания и успешного списания.
    Active,
    /// После одной-двух неудачных попыток списания.
    PastDue,
    /// Отменена: пользователем, магазином или через API.
    Cancelled,
    /// Отклонена после трёх неудачных попыток списания подряд.
    Rejected,
    /// Завершена: выполнено заданное число списаний или наступил срок.
    Expired,
    /// Состояние, которого не было в документации на момент написания.
    #[serde(other)]
    Unknown,
}

impl Subscription {
    /// Будет ли подписка ещё списывать: `Active` и `PastDue` — да;
    /// `Cancelled`, `Rejected` и `Expired` больше не списывают.
    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(
            self.status,
            SubscriptionStatus::Active | SubscriptionStatus::PastDue
        )
    }
}

/// Платёж (транзакция).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Payment {
    /// Номер транзакции: его несут уведомления, по нему делается возврат.
    pub transaction_id: u64,
    /// Состояние платежа.
    pub status: PaymentStatus,
    /// Сумма в валюте платежа, рубли дробью.
    #[serde(default)]
    pub amount: Option<f64>,
    /// Наш номер заказа из [`Order::invoice_id`].
    #[serde(default)]
    pub invoice_id: Option<String>,
    /// Наш идентификатор пользователя из [`Order::account_id`].
    #[serde(default)]
    pub account_id: Option<String>,
    /// Был ли по платежу возврат, полный или частичный.
    #[serde(default)]
    pub refunded: bool,
    /// Тестовый платёж: деньги не списаны.
    #[serde(default)]
    pub test_mode: bool,
}

/// Состояние платежа.
/// Источник: <https://developers.cloudpayments.ru/#statusy-operatsiy>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub enum PaymentStatus {
    /// Ждёт результата 3-D Secure.
    AwaitingAuthentication,
    /// Авторизован, ещё не подтверждён: только при двухстадийной оплате.
    Authorized,
    /// Оплачен: деньги списаны.
    Completed,
    /// Отменён.
    Cancelled,
    /// Отклонён: например, не хватило денег.
    Declined,
    /// Состояние, которого не было в документации на момент написания.
    #[serde(other)]
    Unknown,
}

/// Ошибка вызова API. Секретов не несёт: ни ключа, ни тела запроса.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Не удалось собрать HTTP-клиент.
    #[error("build http client")]
    Build(#[source] reqwest::Error),
    /// Запрос не дошёл или ответ оборвался.
    #[error("{method}: send request")]
    Send {
        /// Метод API.
        method: &'static str,
        /// Ошибка HTTP-клиента.
        #[source]
        source: reqwest::Error,
    },
    /// API ответил статусом, отличным от 200.
    #[error("{method}: status {status}")]
    Status {
        /// Метод API.
        method: &'static str,
        /// Статус ответа.
        status: StatusCode,
    },
    /// Ответ больше мегабайта.
    #[error("{method}: response exceeds {MAX_RESPONSE_BYTES} bytes")]
    TooLarge {
        /// Метод API.
        method: &'static str,
    },
    /// Ответ не разобрался как JSON ожидаемой формы.
    #[error("{method}: decode response")]
    Decode {
        /// Метод API.
        method: &'static str,
        /// Ошибка разбора.
        #[source]
        source: serde_json::Error,
    },
    /// API отказал: `Success = false`.
    #[error("{method}: refused: {message}")]
    Refused {
        /// Метод API.
        method: &'static str,
        /// `Message` из ответа или «no message».
        message: String,
    },
    /// Заказ с подпиской без `account_id` или с `months == 0`: такую
    /// подписку не найти через [`Client::subscriptions`] или API её отвергнет.
    #[error("create order: recurrent order needs account_id and months > 0")]
    InvalidRecurrent,
    /// В ответе на создание заказа нет ссылки на оплату на [`ORDERS_ORIGIN`].
    #[error("create order: no payment url on {ORDERS_ORIGIN} in response")]
    NoPaymentUrl,
}

/// Сайт (терминал) в личном кабинете CloudPayments.
#[derive(Clone)]
pub struct Client {
    base_url: Url,
    public_id: String,
    api_secret: String,
    http: reqwest::Client,
}

impl Client {
    /// Клиент сайта с Public ID и API Secret из его настроек.
    pub fn new(public_id: impl Into<String>, api_secret: impl Into<String>) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .build()
            .map_err(Error::Build)?;
        Ok(Self {
            base_url: Url::parse(API_URL).unwrap_or_else(|_| unreachable!("API_URL is valid")),
            public_id: public_id.into(),
            api_secret: api_secret.into(),
            http,
        })
    }

    /// Слать запросы на `base_url` вместо API CloudPayments: для тестов
    /// потребителей. Путь `base_url` сохраняется: `/mock` и `/mock/` равны.
    #[must_use]
    pub fn with_base_url(mut self, mut base_url: Url) -> Self {
        // `Url::join` заменяет последний сегмент пути, если в конце нет `/`.
        if !base_url.path().ends_with('/') {
            let path = format!("{}/", base_url.path());
            base_url.set_path(&path);
        }
        self.base_url = base_url;
        self
    }

    /// Завести заказ и вернуть ссылку на его оплату.
    ///
    /// Подписка — объект `recurrent` в `JsonData.CloudPayments`, как в
    /// данных виджета. Параметр `SubscriptionBehavior` самого метода умеет
    /// только `CreateWeekly` и `CreateMonthly`, а годовому тарифу нужен
    /// период в двенадцать месяцев. Документация orders/create не обещает,
    /// что страница оплаты читает `recurrent` из `JsonData`: перед
    /// продакшеном проверьте в песочнице, что после оплаты есть подписка.
    /// Источник: <https://developers.cloudpayments.ru/#sozdanie-scheta-dlya-otpravki-po-pochte>
    pub async fn create_order(&self, order: &Order) -> Result<Url, Error> {
        #[derive(Serialize)]
        struct RecurrentJson {
            interval: &'static str,
            period: u32,
        }
        #[derive(Serialize)]
        struct Options {
            recurrent: RecurrentJson,
        }
        #[derive(Serialize)]
        struct JsonData {
            #[serde(rename = "CloudPayments")]
            cloud_payments: Options,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "PascalCase")]
        struct Request<'a> {
            /// Рубли числом с копейками: `9490.00`, без потерь на `f64`.
            amount: Box<RawValue>,
            currency: &'static str,
            description: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            email: Option<&'a str>,
            #[serde(rename = "InvoiceId", skip_serializing_if = "Option::is_none")]
            invoice_id: Option<&'a str>,
            #[serde(rename = "AccountId", skip_serializing_if = "Option::is_none")]
            account_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            success_redirect_url: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            fail_redirect_url: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            json_data: Option<JsonData>,
        }
        #[derive(Deserialize)]
        struct Model {
            #[serde(rename = "Url")]
            url: Option<Url>,
        }

        const METHOD: &str = "create order";
        if order
            .recurrent
            .is_some_and(|r| r.months == 0 || order.account_id.is_none())
        {
            return Err(Error::InvalidRecurrent);
        }
        let request = Request {
            amount: rubles(order.amount_kopecks),
            currency: "RUB",
            description: &order.description,
            email: order.email.as_deref(),
            invoice_id: order.invoice_id.as_deref(),
            account_id: order.account_id.as_deref(),
            success_redirect_url: order.success_redirect_url.as_ref().map(Url::as_str),
            fail_redirect_url: order.fail_redirect_url.as_ref().map(Url::as_str),
            json_data: order.recurrent.map(|recurrent| JsonData {
                cloud_payments: Options {
                    recurrent: RecurrentJson {
                        interval: "Month",
                        period: recurrent.months,
                    },
                },
            }),
        };

        let model: Option<Model> = self.call(METHOD, "orders/create", &request, None).await?;
        model
            .and_then(|model| model.url)
            // Иной источник `form-action` страницы не пустит: лучше честная ошибка.
            .filter(|url| url.origin().ascii_serialization() == ORDERS_ORIGIN)
            .ok_or(Error::NoPaymentUrl)
    }

    /// Подписки пользователя `account_id`, в том числе завершённые.
    /// Источник: <https://developers.cloudpayments.ru/#poisk-podpisok>
    pub async fn subscriptions(&self, account_id: &str) -> Result<Vec<Subscription>, Error> {
        #[derive(Serialize)]
        struct Request<'a> {
            #[serde(rename = "accountId")]
            account_id: &'a str,
        }

        let subscriptions: Option<Vec<Box<RawValue>>> = self
            .call(
                "find subscriptions",
                "subscriptions/find",
                &Request { account_id },
                None,
            )
            .await?;
        // Запись неожиданной формы пропускается: одна странная подписка не
        // должна мешать найти и отменить остальные.
        Ok(subscriptions
            .unwrap_or_default()
            .iter()
            .filter_map(|raw| serde_json::from_str(raw.get()).ok())
            .collect())
    }

    /// Отменить подписку: списаний по ней больше не будет.
    /// Источник: <https://developers.cloudpayments.ru/#otmena-podpiski-na-rekurrentnye-platezhi>
    pub async fn cancel_subscription(&self, id: &str) -> Result<(), Error> {
        #[derive(Serialize)]
        struct Request<'a> {
            #[serde(rename = "Id")]
            id: &'a str,
        }

        let _: Option<serde::de::IgnoredAny> = self
            .call(
                "cancel subscription",
                "subscriptions/cancel",
                &Request { id },
                None,
            )
            .await?;
        Ok(())
    }

    /// Платёж по номеру транзакции из уведомления Pay: сверить сумму,
    /// заказ и состояние, прежде чем выдать покупку.
    /// Источник: <https://developers.cloudpayments.ru/#prosmotr-tranzaktsii>
    pub async fn payment(&self, transaction_id: u64) -> Result<Payment, Error> {
        #[derive(Serialize)]
        struct Request {
            #[serde(rename = "TransactionId")]
            transaction_id: u64,
        }

        const METHOD: &str = "get payment";
        self.call(METHOD, "payments/get", &Request { transaction_id }, None)
            .await?
            .ok_or(Error::Decode {
                method: METHOD,
                source: serde::de::Error::missing_field("Model"),
            })
    }

    /// Вернуть `amount_kopecks` из оплаченного платежа `transaction_id`,
    /// целиком или частично, и получить номер транзакции возврата.
    ///
    /// `request_id` — ключ идемпотентности (`X-Request-ID`): повтор с тем же
    /// ключом в течение часа не вернёт деньги второй раз. После таймаута
    /// повторяйте с прежним ключом, новый возврат — с новым, например
    /// `refund-{номер заказа}`. Платежи старше года не возвращаются.
    /// Источник: <https://developers.cloudpayments.ru/#vozvrat-deneg>
    pub async fn refund(
        &self,
        transaction_id: u64,
        amount_kopecks: u64,
        request_id: &str,
    ) -> Result<u64, Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "PascalCase")]
        struct Request {
            transaction_id: u64,
            amount: Box<RawValue>,
        }
        #[derive(Deserialize)]
        struct Model {
            #[serde(rename = "TransactionId")]
            transaction_id: u64,
        }

        const METHOD: &str = "refund";
        let request = Request {
            transaction_id,
            amount: rubles(amount_kopecks),
        };
        let model: Option<Model> = self
            .call(METHOD, "payments/refund", &request, Some(request_id))
            .await?;
        model
            .map(|model| model.transaction_id)
            .ok_or(Error::Decode {
                method: METHOD,
                source: serde::de::Error::missing_field("Model"),
            })
    }

    /// Послать запрос методу `path` и разобрать `Model` ответа; `None` —
    /// `Model` в ответе нет. `Success = false` — ошибка с `Message`.
    async fn call<T: DeserializeOwned>(
        &self,
        method: &'static str,
        path: &str,
        body: &impl Serialize,
        request_id: Option<&str>,
    ) -> Result<Option<T>, Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Envelope {
            success: bool,
            message: Option<String>,
            /// Разбирается в `T` только при успехе: у отказа `Model` бывает
            /// любой формы, а нужен `Message`.
            model: Option<Box<RawValue>>,
        }

        let url = self
            .base_url
            .join(path)
            .unwrap_or_else(|_| unreachable!("API paths are relative"));
        let mut request = self
            .http
            .post(url)
            .basic_auth(&self.public_id, Some(&self.api_secret))
            .json(body);
        if let Some(request_id) = request_id {
            request = request.header("X-Request-ID", request_id);
        }
        let mut response = request
            .send()
            .await
            .map_err(|source| Error::Send { method, source })?;

        let status = response.status();
        if status != StatusCode::OK {
            return Err(Error::Status { method, status });
        }

        let mut raw = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|source| Error::Send { method, source })?
        {
            if raw.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(Error::TooLarge { method });
            }
            raw.extend_from_slice(&chunk);
        }

        let envelope: Envelope =
            serde_json::from_slice(&raw).map_err(|source| Error::Decode { method, source })?;
        if !envelope.success {
            return Err(Error::Refused {
                method,
                message: envelope
                    .message
                    .filter(|message| !message.is_empty())
                    .unwrap_or_else(|| "no message".into()),
            });
        }
        envelope
            .model
            .map(|model| serde_json::from_str(model.get()))
            .transpose()
            .map_err(|source| Error::Decode { method, source })
    }
}

/// Рубли числом с копейками: `9490.00`, без потерь на `f64`.
fn rubles(kopecks: u64) -> Box<RawValue> {
    RawValue::from_string(format!("{}.{:02}", kopecks / 100, kopecks % 100))
        .unwrap_or_else(|_| unreachable!("digits with a dot are a JSON number"))
}

/// Сверить подпись уведомления из заголовка `Content-HMAC` с телом запроса
/// как оно пришло: base64 от HMAC-SHA256 тела на API Secret. Второй
/// заголовок, `X-Content-HMAC`, считается от раскодированных параметров, и
/// сверять его пришлось бы с телом, которого на входе нет.
/// Источник: <https://developers.cloudpayments.ru/#proverka-uvedomleniy>
#[must_use]
pub fn verify(api_secret: &str, body: &[u8], signature: &str) -> bool {
    let Ok(signature) = BASE64.decode(signature.trim()) else {
        return false;
    };
    mac(api_secret, body).verify_slice(&signature).is_ok()
}

/// Подпись тела так, как её ставит CloudPayments: для тестов потребителей.
#[must_use]
pub fn sign(api_secret: &str, body: &[u8]) -> String {
    BASE64.encode(mac(api_secret, body).finalize().into_bytes())
}

fn mac(api_secret: &str, body: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(api_secret.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC takes a key of any length"));
    mac.update(body);
    mac
}

#[cfg(test)]
mod tests;
