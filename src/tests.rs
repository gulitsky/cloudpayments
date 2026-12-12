use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Bytes,
    extract::{OriginalUri, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};

use super::*;

/// Что пришло на поддельный API: путь, тело и `X-Request-ID` каждого запроса.
type Seen = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

/// API CloudPayments: отвечает `answer` и запоминает путь и тело.
async fn server(answer: &'static str) -> (Client, Seen) {
    let seen = Seen::default();
    let expected = format!("Basic {}", BASE64.encode("pk_test:api-secret"));
    let app = Router::new()
        .fallback(
            async move |State(seen): State<Seen>,
                        OriginalUri(uri): OriginalUri,
                        headers: HeaderMap,
                        body: Bytes|
                        -> Response {
                if headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    != Some(expected.as_str())
                {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                seen.lock().expect("lock").push((
                    uri.path().to_owned(),
                    String::from_utf8_lossy(&body).into_owned(),
                    headers
                        .get("x-request-id")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned),
                ));
                ([(header::CONTENT_TYPE, "application/json")], answer).into_response()
            },
        )
        .with_state(Arc::clone(&seen));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("порт");
    let address = listener.local_addr().expect("адрес");
    tokio::spawn(async move { axum::serve(listener, app).await });

    let client = Client::new("pk_test", "api-secret")
        .expect("клиент")
        .with_base_url(Url::parse(&format!("http://{address}/")).expect("адрес сервера"));
    (client, seen)
}

#[tokio::test]
async fn create_order() {
    let (client, seen) = server(
        r#"{"Model":{"Id":"gAS","Url":"https://orders.cloudpayments.ru/d/gAS"},"Success":true,"Message":null}"#,
    )
    .await;

    let url = client
        .create_order(&Order {
            amount_kopecks: 949_000,
            description: "Gulitsky Skills: Pro на год".into(),
            email: Some("seller@example.com".into()),
            invoice_id: Some("cs-7".into()),
            account_id: Some("42".into()),
            recurrent: Some(Recurrent { months: 12 }),
            ..Order::default()
        })
        .await
        .expect("заказ");

    assert_eq!(url.as_str(), "https://orders.cloudpayments.ru/d/gAS");
    let seen = seen.lock().expect("lock");
    let (path, body, _) = &seen[0];
    assert_eq!(path, "/orders/create");
    assert!(body.contains(r#""Amount":9490.00"#), "{body}");
    assert!(
        body.contains(
            r#""JsonData":{"CloudPayments":{"recurrent":{"interval":"Month","period":12}}}"#
        ),
        "{body}"
    );
    let json: serde_json::Value = serde_json::from_str(body).expect("JSON");
    assert_eq!(json["InvoiceId"], "cs-7");
    assert_eq!(json["AccountId"], "42");
    assert_eq!(json["Currency"], "RUB");
}

#[tokio::test]
async fn create_one_off_order() {
    let (client, seen) =
        server(r#"{"Model":{"Url":"https://orders.cloudpayments.ru/d/x"},"Success":true}"#).await;

    client
        .create_order(&Order {
            amount_kopecks: 99_005,
            description: "d".into(),
            ..Order::default()
        })
        .await
        .expect("заказ");

    let body = &seen.lock().expect("lock")[0].1;
    assert!(body.contains(r#""Amount":990.05"#), "{body}");
    assert!(
        !body.contains("JsonData") && !body.contains("InvoiceId"),
        "{body}"
    );
}

#[tokio::test]
async fn refusal_and_bad_status_are_errors() {
    let (client, _) = server(r#"{"Success":false,"Message":"Invalid Amount value"}"#).await;

    let error = client
        .create_order(&Order::default())
        .await
        .expect_err("отказ");
    assert!(
        error.to_string().contains("Invalid Amount value"),
        "{error}"
    );

    let client = Client {
        api_secret: "другой".into(),
        ..client
    };
    let error = client
        .cancel_subscription("sc_1")
        .await
        .expect_err("чужой ключ");
    assert!(error.to_string().contains("status 401"), "{error}");
}

#[tokio::test]
async fn find_and_cancel_subscriptions() {
    let (client, seen) = server(
        r#"{"Model":[
            {"Id":"sc_1","AccountId":"42","Status":"Cancelled"},
            {"Id":"sc_bad","AccountId":"42","Status":"Active","StartDateIso":0},
            {"Id":"sc_2","AccountId":"42","Status":"PastDue","Amount":949.5,"Interval":"Month",
                "Period":12,"StartDateIso":"2021-11-03T21:00:00"}
        ],"Success":true,"Message":null}"#,
    )
    .await;

    let subscriptions = client.subscriptions("42").await.expect("подписки");
    assert_eq!(subscriptions.len(), 2);
    assert!(!subscriptions[0].is_live());
    let live = &subscriptions[1];
    assert!(live.is_live());
    assert_eq!(live.id, "sc_2");
    assert_eq!(live.amount, Some(949.5));
    assert_eq!(live.period, Some(12));
    assert_eq!(
        live.start_date,
        Some("2021-11-03T21:00:00".parse().expect("дата"))
    );

    client.cancel_subscription("sc_2").await.expect("отмена");
    let seen = seen.lock().expect("lock");
    assert_eq!(*seen, [
        (
            "/subscriptions/find".into(),
            r#"{"accountId":"42"}"#.into(),
            None
        ),
        (
            "/subscriptions/cancel".into(),
            r#"{"Id":"sc_2"}"#.into(),
            None
        ),
    ]);
}

#[tokio::test]
async fn get_payment() {
    let (client, seen) = server(
        r#"{"Model":{"TransactionId":504,"Amount":990.05,"Currency":"RUB","InvoiceId":"cs-7",
            "AccountId":"42","Status":"Completed","StatusCode":3,"Refunded":false,
            "TestMode":true},"Success":true,"Message":null}"#,
    )
    .await;

    let payment = client.payment(504).await.expect("платёж");
    assert_eq!(payment.transaction_id, 504);
    assert_eq!(payment.status, PaymentStatus::Completed);
    assert_eq!(payment.amount, Some(990.05));
    assert_eq!(payment.invoice_id.as_deref(), Some("cs-7"));
    assert!(payment.test_mode && !payment.refunded);
    assert_eq!(
        seen.lock().expect("lock")[0],
        (
            "/payments/get".into(),
            r#"{"TransactionId":504}"#.into(),
            None
        )
    );
}

#[tokio::test]
async fn refund_is_idempotent_by_request_id() {
    let (client, seen) =
        server(r#"{"Model":{"TransactionId":568},"Success":true,"Message":null}"#).await;

    let refund = client
        .refund(455, 10_050, "refund-cs-7")
        .await
        .expect("возврат");
    assert_eq!(refund, 568);
    assert_eq!(
        seen.lock().expect("lock")[0],
        (
            "/payments/refund".into(),
            r#"{"TransactionId":455,"Amount":100.50}"#.into(),
            Some("refund-cs-7".into())
        )
    );
}

#[tokio::test]
async fn recurrent_order_needs_account_and_months() {
    let (client, seen) = server(r#"{"Success":true}"#).await;
    for order in [
        Order {
            recurrent: Some(Recurrent { months: 12 }),
            ..Order::default()
        },
        Order {
            account_id: Some("42".into()),
            recurrent: Some(Recurrent { months: 0 }),
            ..Order::default()
        },
    ] {
        let error = client.create_order(&order).await.expect_err("отказ");
        assert!(matches!(error, Error::InvalidRecurrent), "{error}");
    }
    assert!(seen.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn base_url_keeps_its_path() {
    let (client, seen) = server(r#"{"Success":true}"#).await;
    let base = client.base_url.join("mock").expect("адрес");
    client
        .with_base_url(base)
        .cancel_subscription("sc_1")
        .await
        .expect("отмена");
    assert_eq!(
        seen.lock().expect("lock")[0].0,
        "/mock/subscriptions/cancel"
    );
}

#[tokio::test]
async fn refusal_with_model_keeps_message() {
    let (client, _) = server(r#"{"Success":false,"Message":"Account not found","Model":{}}"#).await;
    let error = client.subscriptions("42").await.expect_err("отказ");
    assert!(error.to_string().contains("Account not found"), "{error}");
}

#[tokio::test]
async fn foreign_payment_url_is_an_error() {
    let (client, _) =
        server(r#"{"Model":{"Url":"https://evil.example/d/x"},"Success":true}"#).await;
    let error = client
        .create_order(&Order::default())
        .await
        .expect_err("чужой источник");
    assert!(matches!(error, Error::NoPaymentUrl), "{error}");
}

#[test]
fn odd_subscription_fields_do_not_fail() {
    let list: Vec<Subscription> = serde_json::from_str(
        r#"[
            {"Id":"a","Status":"Active","Amount":null,"StartDateIso":"2021-11-03T21:00:00Z"},
            {"Id":"b","Status":"Active","StartDateIso":"2021-11-04T00:00:00+03:00"},
            {"Id":"c","Status":"Active","StartDateIso":"вчера"},
            {"Id":"d","Status":"Active","StartDateIso":null}
        ]"#,
    )
    .expect("подписки");
    let utc: DateTime = "2021-11-03T21:00:00".parse().expect("дата");
    assert_eq!(list[0].amount, None);
    assert_eq!(list[0].start_date, Some(utc));
    assert_eq!(list[1].start_date, Some(utc));
    assert_eq!(list[2].start_date, None);
    assert_eq!(list[3].start_date, None);
}

#[test]
fn unknown_status_is_not_live() {
    let subscription: Subscription =
        serde_json::from_str(r#"{"Id":"sc_3","Status":"Frozen"}"#).expect("подписка");
    assert_eq!(subscription.status, SubscriptionStatus::Unknown);
    assert!(!subscription.is_live());
}

/// Эталон — тело Pay-уведомления и его `Content-HMAC`, посчитанный
/// независимо на Python: `base64(hmac.new(secret, body, sha256).digest())`.
#[test]
fn verify_notification_signature() {
    let body = b"TransactionId=1&Amount=990.00&InvoiceId=cs-7&AccountId=42&Status=Completed";
    let signature = "Xb0wBqRwXOROvyoEwApIpPW33a5uL8Iw3vDSEQLbIoI=";
    let key = "api-secret";

    assert!(verify(key, body, signature), "sign = {}", sign(key, body));
    assert!(!verify("другой", body, signature));
    assert!(!verify(key, body, "не base64"));
    assert!(!verify(key, &[&body[..], b"1"].concat(), signature));
}
