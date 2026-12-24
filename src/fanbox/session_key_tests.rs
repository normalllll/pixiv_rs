//! The session key exchange against a FANBOX on this computer that checks
//! signatures with another library than the one that made them.
use super::{session_key::replaced_session, *};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const CHALLENGE: &str = "challenge-\u{e9}\u{ff}-1";

#[derive(Default)]
struct State {
    /// The account of the session "one"; every other session is a guest's
    /// unless [`State::next`] names it.
    account: String,
    key: Option<VerifyingKey>,
    /// The session a registration or proof replaces the current one with, and
    /// the account it belongs to.
    next: Option<(String, String)>,
    refuses_registration: bool,
    requests: Vec<String>,
}

struct Fanbox {
    origin: String,
    state: Arc<Mutex<State>>,
}

impl Fanbox {
    async fn start(state: State) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(state));
        let shared = state.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let state = shared.clone();
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut buffer = [0u8; 4096];
                    let (head, body) = loop {
                        let read = stream.read(&mut buffer).await.unwrap_or(0);
                        if read == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buffer[..read]);
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let length = header(head, "content-length")
                                .and_then(|value| value.parse().ok())
                                .unwrap_or(0);
                            if body.len() >= length {
                                break (head.to_owned(), body.to_owned());
                            }
                        }
                    };
                    let answer = state.lock().unwrap().answer(&head, &body);
                    let _ = stream.write_all(answer.as_bytes()).await;
                });
            }
        });
        Self { origin, state }
    }

    fn api(&self) -> FanboxApi {
        FanboxApi::at("one", &self.origin, false)
    }

    fn requests(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().requests)
    }
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

impl State {
    fn answer(&mut self, head: &str, body: &str) -> String {
        let path = head.split(' ').nth(1).unwrap().to_owned();
        let session = header(head, "cookie").unwrap().replace("FANBOXSESSID=", "");
        self.requests.push(format!("{path} {session}"));
        let account = match &self.next {
            _ if session == "one" => self.account.clone(),
            Some((next, account)) if *next == session => account.clone(),
            _ => String::new(),
        };
        if path == "/" {
            let metadata = json!({"csrfToken": format!("csrf-{session}"), "context": {"user": {"userId": account, "name": "Reader"}}});
            return reply(
                200,
                "",
                &format!("<html><head><meta name=\"metadata\" content='{metadata}'></head></html>"),
            );
        }
        if header(head, "x-csrf-token") != Some("csrf-one".into()) {
            return reply(400, "", r#"{"error":"general_error"}"#);
        }
        if path == "/pop.createChallenge" {
            return reply(
                200,
                "",
                &json!({"body": {"challenge": CHALLENGE}}).to_string(),
            );
        }
        let answer: Value = serde_json::from_str(body).unwrap();
        assert_eq!(answer["returnTo"], "https://www.fanbox.cc/");
        let key = match path.as_str() {
            "/pop.registerKey" if self.refuses_registration => {
                return reply(401, "", r#"{"error":"force_refresh"}"#);
            }
            "/pop.registerKey" => {
                let jwk = &answer["publicKey"];
                assert_eq!((&jwk["kty"], &jwk["crv"]), (&json!("EC"), &json!("P-256")));
                let mut point = vec![4];
                for coordinate in ["x", "y"] {
                    point.extend(
                        URL_SAFE_NO_PAD
                            .decode(jwk[coordinate].as_str().unwrap())
                            .unwrap(),
                    );
                }
                self.key = Some(VerifyingKey::from_sec1_bytes(&point).unwrap());
                self.key
            }
            "/pop.verifySignature" => {
                assert!(answer.get("publicKey").is_none());
                self.key
            }
            other => panic!("unexpected request {other}"),
        };
        let signature = URL_SAFE_NO_PAD
            .decode(answer["signature"].as_str().unwrap())
            .unwrap();
        let signature = Signature::from_slice(&signature).unwrap();
        let signed: Vec<u8> = CHALLENGE.chars().map(|char| char as u8).collect();
        if key.is_none_or(|key| key.verify(&signed, &signature).is_err()) {
            return reply(401, "", r#"{"error":"general_error"}"#);
        }
        let cookie = match &self.next {
            Some((next, _)) => format!(
                "Set-Cookie: FANBOXSESSID={next}; Path=/; Domain=.fanbox.cc; Secure; HttpOnly\r\n"
            ),
            None => String::new(),
        };
        reply(200, &cookie, r#"{"body":{}}"#)
    }
}

fn reply(status: u16, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn signed_in() -> State {
    State {
        account: "7".into(),
        ..State::default()
    }
}

#[tokio::test]
async fn a_registered_key_proves_the_session_again() {
    let fanbox = Fanbox::start(signed_in()).await;
    let api = fanbox.api();
    assert_eq!(
        api.get_account().await.unwrap(),
        FanboxAccount {
            user_id: "7".into(),
            name: "Reader".into()
        }
    );
    let key = new_key().await;
    assert_ne!(key, new_key().await);
    let replaced = api.register_session_key(key.clone(), "7".into()).await;
    assert_eq!(replaced.unwrap(), None);
    assert_eq!(api.prove_session_key(key, "7".into()).await.unwrap(), None);
    let other = new_key().await;
    let refused = api.prove_session_key(other, "7".into()).await.unwrap_err();
    assert_eq!(refused.status, Some(401));
}

#[tokio::test]
async fn a_replaced_session_is_reported_and_used_only_when_told() {
    let fanbox = Fanbox::start(State {
        next: Some(("two".into(), "7".into())),
        ..signed_in()
    })
    .await;
    let api = fanbox.api();
    let key = new_key().await;
    let replaced = api.register_session_key(key, "7".into()).await.unwrap();
    assert_eq!(replaced.as_deref(), Some("two"));
    assert_eq!(
        fanbox.requests().last().unwrap(),
        "/ two",
        "whose session it is was asked"
    );
    api.get_account().await.unwrap();
    assert_eq!(fanbox.requests(), ["/ one"]);
    api.use_session("two".into()).await.unwrap();
    assert_eq!(api.get_account().await.unwrap().user_id, "7");
    assert_eq!(fanbox.requests(), ["/ two"]);
}

#[tokio::test]
async fn a_session_of_a_guest_or_someone_else_is_never_returned() {
    for account in ["", "8"] {
        let fanbox = Fanbox::start(State {
            next: Some(("two".into(), account.into())),
            ..signed_in()
        })
        .await;
        let key = new_key().await;
        let api = fanbox.api();
        assert!(api.register_session_key(key, "7".into()).await.is_err());
        fanbox.requests();
        api.get_account().await.unwrap();
        assert_eq!(fanbox.requests(), ["/ one"]);
    }
}

#[tokio::test]
async fn nothing_is_registered_for_another_account_a_guest_or_an_unverified_connection() {
    for account in ["", "8"] {
        let fanbox = Fanbox::start(State {
            account: account.into(),
            ..State::default()
        })
        .await;
        let key = new_key().await;
        let refused = fanbox.api().register_session_key(key, "7".into()).await;
        assert_eq!(refused.unwrap_err().status, Some(401));
        assert_eq!(fanbox.requests(), ["/ one"], "only the page was read");
    }
    let fanbox = Fanbox::start(signed_in()).await;
    let key = new_key().await;
    let api = FanboxApi::at("one", &fanbox.origin, true);
    assert!(api.register_session_key(key, "7".into()).await.is_err());
    assert!(fanbox.requests().is_empty());
}

#[tokio::test]
async fn a_refused_registration_is_not_tried_again() {
    let fanbox = Fanbox::start(State {
        refuses_registration: true,
        ..signed_in()
    })
    .await;
    let key = new_key().await;
    let error = fanbox
        .api()
        .register_session_key(key.clone(), "7".into())
        .await
        .unwrap_err();
    assert_eq!(error.status, Some(401));
    assert_eq!(fanbox.requests().len(), 3);
    assert!(!format!("{error:?}").contains(&key));
}

#[tokio::test]
async fn a_key_that_cannot_be_read_sends_nothing() {
    let fanbox = Fanbox::start(signed_in()).await;
    for key in ["", "not base64!", "AAAA"] {
        assert!(
            fanbox
                .api()
                .prove_session_key(key.into(), "7".into())
                .await
                .is_err()
        );
    }
    assert!(fanbox.requests().is_empty());
}

#[test]
fn only_a_secure_session_of_fanbox_replaces_one() {
    for (header, session) in [
        ("FANBOXSESSID=7_a; Path=/; Secure; HttpOnly", Some("7_a")),
        (
            "FANBOXSESSID=7_a; Domain=.fanbox.cc; Max-Age=60; Secure",
            Some("7_a"),
        ),
        ("FANBOXSESSID=7_a; Domain=.fanbox.cc", None),
        ("FANBOXSESSID=7_a; Domain=.example.com; Secure", None),
        ("FANBOXSESSID=7_a; Domain=evilfanbox.cc; Secure", None),
        ("FANBOXSESSID=deleted; Max-Age=0; Secure", None),
        ("FANBOXSESSID=; Secure", None),
        ("other=7_a; Secure", None),
    ] {
        assert_eq!(replaced_session(header).as_deref(), session, "{header}");
    }
}

async fn new_key() -> String {
    let api = FanboxApi::at("one", "http://127.0.0.1", false);
    api.create_session_key().await.unwrap()
}
