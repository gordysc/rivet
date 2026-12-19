//! Signing up, in and out.

use rivet_core::account::{Me, Secret, SignIn, SignOut, SignUp};
use rivet_core::{ApiError, ErrorCode};
use rivet_server::bus::Bus;
use sqlx::PgPool;

use crate::harness::{PASSWORD, Person, serve};

#[sqlx::test]
async fn an_account_signs_in_and_out(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::sign_up(&address, "Ada Lovelace").await;
    assert_eq!(ada.call(Me {}).await.unwrap().account.email, "ada.lovelace@example.com");

    // The address matches in any case, and each sign-in is its own session.
    let sign_in = |email: &str, password: &str| SignIn { email: email.into(), password: Secret::new(password) };
    let again = Person::stranger(&address).call(sign_in("ADA.Lovelace@example.com", PASSWORD)).await.unwrap();
    let phone = Person { token: Some(again.token), ..Person::stranger(&address) };
    ada.call(SignOut {}).await.unwrap();
    assert_eq!(ada.refused(Me {}).await, ErrorCode::Unauthenticated);
    assert!(phone.call(Me {}).await.is_ok());

    // A wrong password and an unknown address can't be told apart.
    let wrong = phone.call(sign_in("ada.lovelace@example.com", "not her password")).await.unwrap_err();
    let unknown = phone.call(sign_in("nobody@example.com", PASSWORD)).await.unwrap_err();
    assert_eq!(wrong, unknown);
}

#[sqlx::test]
async fn a_misread_request_is_explained_without_repeating_it(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let refusal = async |body: &'static str| {
        let url = format!("http://{address}/api/accounts.signIn");
        reqwest::Client::new().post(url).body(body).send().await.unwrap().json::<ApiError>().await.unwrap()
    };
    let error = refusal(r#"{"email": "ada@example.com", "password": 8675309}"#).await;
    assert_eq!(error.code, ErrorCode::Invalid);
    assert!(!error.message.contains("8675309"), "{}", error.message);
    assert!(refusal(r#"{"email": "ada@example.com"}"#).await.message.contains("missing field `password`"));
}

#[sqlx::test]
async fn bad_sign_ups_are_refused(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    Person::sign_up(&address, "Ada").await;
    let sign_up =
        |email: &str, name: &str, password: &str| SignUp { email: email.into(), name: name.into(), password: Secret::new(password) };
    let stranger = Person::stranger(&address);
    for (request, code) in [
        (sign_up("Ada@Example.com", "Another Ada", PASSWORD), ErrorCode::Conflict),
        (sign_up("not an email", "Bob", PASSWORD), ErrorCode::Invalid),
        (sign_up("bob@example.com", "  ", PASSWORD), ErrorCode::Invalid),
        (sign_up("bob@example.com", "Bob", "short"), ErrorCode::Invalid),
    ] {
        assert_eq!(stranger.refused(request).await, code);
    }
    assert_eq!(stranger.refused(Me {}).await, ErrorCode::Unauthenticated);
}
