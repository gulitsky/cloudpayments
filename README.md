# cloudpayments

[![CI](https://github.com/gulitsky/cloudpayments/actions/workflows/ci.yml/badge.svg)](https://github.com/gulitsky/cloudpayments/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/cloudpayments.svg)](https://crates.io/crates/cloudpayments)
[![docs.rs](https://docs.rs/cloudpayments/badge.svg)](https://docs.rs/cloudpayments)
[![License](https://img.shields.io/crates/l/cloudpayments.svg)](LICENSE)

Клиент [API CloudPayments][api] для Rust: ссылка на оплату заказа, в том
числе с подпиской на регулярные списания, поиск и отмена подписок, проверка
подписи уведомлений.

Крейт покрывает ровно то, что нужно сайту с платной подпиской: выставить
счёт, узнать, что у пользователя ещё списывает, отменить это и убедиться, что
уведомление о платеже пришло от CloudPayments. Запросы идут через [reqwest]
с rustls, API Secret не попадает в ошибки.

## Установка

```bash
cargo add cloudpayments
```

## Быстрый старт

```rust
use cloudpayments::{Client, Order, Recurrent};

let client = Client::new("pk_...", api_secret)?;

let url = client
    .create_order(&Order {
        amount_kopecks: 949_000, // 9 490,00 ₽
        description: "Подписка на год".into(),
        email: Some("user@example.com".into()),
        invoice_id: Some("order-17".into()),
        account_id: Some("user-42".into()),
        success_redirect_url: Some("https://example.com/paid".parse()?),
        fail_redirect_url: Some("https://example.com/failed".parse()?),
        recurrent: Some(Recurrent { months: 12 }),
    })
    .await?;

// Отправьте пользователя на `url`: это страница оплаты на ORDERS_ORIGIN.
```

`recurrent: None` — разовая оплата. С `Recurrent { months }` после первой
оплаты CloudPayments заводит подписку и списывает ту же сумму раз в `months`
месяцев. Сумма — в копейках, валюта — рубли.

Ссылка всегда ведёт на `ORDERS_ORIGIN` (`https://orders.cloudpayments.ru`):
ответ с иной ссылкой — ошибка `Error::NoPaymentUrl`. Константу удобно
вписать в `form-action` Content Security Policy.

## Разовые покупки

```rust
// Из уведомления Pay (после verify): сверить платёж до выдачи покупки.
let payment = client.payment(transaction_id).await?;
if payment.status == PaymentStatus::Completed && payment.invoice_id.as_deref() == Some("order-17") {
    // выдать покупку
}

// Возврат 100,50 ₽: с тем же ключом повтор после таймаута не вернёт деньги дважды.
let refund_id = client.refund(transaction_id, 10_050, "refund-order-17").await?;
```

`request_id` уходит заголовком `X-Request-ID`: CloudPayments помнит его час.
Платежи старше года не возвращаются.

## Подписки

```rust
for subscription in client.subscriptions("user-42").await? {
    if subscription.is_live() {
        client.cancel_subscription(&subscription.id).await?;
    }
}
```

`subscriptions` возвращает все подписки пользователя по `AccountId`, в том
числе завершённые. `is_live` отвечает, будет ли подписка ещё списывать:
да у `Active` и `PastDue`, нет у `Cancelled`, `Rejected` и `Expired`.
Состояние, которого нет в документации, приходит как `Unknown`.

## Уведомления

CloudPayments подписывает каждое уведомление заголовком `Content-HMAC`:
base64 от HMAC-SHA256 тела запроса на API Secret. Сверяйте его с телом ровно
так, как оно пришло, до разбора:

```rust
if !cloudpayments::verify(&api_secret, &body, content_hmac) {
    // Не от CloudPayments: отвечаем 401 и ничего не делаем.
}
```

Для тестов есть `sign`, ставящий ту же подпись, и `Client::with_base_url`,
направляющий запросы на поддельный API.

## Разработка

```bash
cargo nextest run
cargo clippy --all-targets -- -D warnings
cargo +nightly fmt # .rustfmt.toml использует нестабильные опции
```

## Лицензия

[MIT](LICENSE)

[api]: https://developers.cloudpayments.ru/#api
[reqwest]: https://github.com/seanmonstar/reqwest
