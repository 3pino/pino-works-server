//! `/api/indexes` through HTTP, in dev mode.

use pinohub_server::testing::DevServer;
use reqwest::{Method, RequestBuilder, Response};
use serde_json::{Value, json};

const ALICE: &str = "alice@example";
const BOB: &str = "bob@example";
const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const AGE: &str = "pinohub-index-age-ms";

fn req(s: &DevServer, method: Method, user: &str, path: &str) -> RequestBuilder {
    reqwest::Client::new()
        .request(method, s.url(path))
        .header("x-dev-user", user)
}

async fn put(s: &DevServer, user: &str, age_ms: u64, body: &[u8]) -> bool {
    let res = req(
        s,
        Method::PUT,
        user,
        &format!("/api/indexes/{KEY}?age_ms={age_ms}"),
    )
    .body(body.to_vec())
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);
    res.json::<Value>().await.unwrap()["stored"]
        .as_bool()
        .unwrap()
}

async fn get(s: &DevServer, user: &str) -> Response {
    req(s, Method::GET, user, &format!("/api/indexes/{KEY}"))
        .send()
        .await
        .unwrap()
}

async fn body(s: &DevServer, user: &str) -> Vec<u8> {
    let res = get(s, user).await;
    assert_eq!(res.status(), 200);
    res.bytes().await.unwrap().to_vec()
}

async fn list(s: &DevServer, user: &str) -> Vec<Value> {
    let res = req(s, Method::GET, user, "/api/indexes")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    res.json().await.unwrap()
}

async fn delete(s: &DevServer, user: &str) -> u16 {
    req(s, Method::DELETE, user, &format!("/api/indexes/{KEY}"))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn a_result_is_kept_for_its_user_only() {
    let s = DevServer::start().await;
    assert_eq!(list(&s, ALICE).await, Vec::<Value>::new());
    assert_eq!(get(&s, ALICE).await.status(), 404);

    // larger than the limit a request has by default
    let content = vec![7u8; 3 * 1024 * 1024];
    assert!(put(&s, ALICE, 5_000, &content).await);
    let res = get(&s, ALICE).await;
    assert_eq!(res.status(), 200);
    assert_eq!(
        res.headers()["content-length"],
        content.len().to_string().as_str()
    );
    let etag = res.headers()["etag"].to_str().unwrap().to_owned();
    let age: u64 = res.headers()[AGE].to_str().unwrap().parse().unwrap();
    assert!((5_000..60_000).contains(&age), "{age}");
    assert_eq!(res.bytes().await.unwrap().to_vec(), content);

    let items = list(&s, ALICE).await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["key"], json!(KEY));
    assert_eq!(items[0]["etag"], json!(etag));
    assert!(items[0]["age_ms"].as_u64().unwrap() >= 5_000);

    let again = req(&s, Method::GET, ALICE, &format!("/api/indexes/{KEY}"))
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 304);
    assert!(again.headers().contains_key(AGE));

    // another user neither sees nor removes it
    assert_eq!(list(&s, BOB).await, Vec::<Value>::new());
    assert_eq!(get(&s, BOB).await.status(), 404);
    assert_eq!(delete(&s, BOB).await, 204);
    assert!(put(&s, BOB, 0, b"bob's").await);
    assert_eq!(body(&s, ALICE).await, content);
    assert_eq!(body(&s, BOB).await, b"bob's");
}

#[tokio::test]
async fn the_result_whose_reading_began_later_stays() {
    let s = DevServer::start().await;
    assert!(put(&s, ALICE, 0, b"new").await);
    // sent later, but its reading began a minute before
    assert!(!put(&s, ALICE, 60_000, b"old").await);
    assert_eq!(body(&s, ALICE).await, b"new");
    assert!(put(&s, ALICE, 0, b"newer").await);
    assert_eq!(body(&s, ALICE).await, b"newer");

    // nothing of the refused one is left
    let users = std::fs::read_dir(s.dir.path().join("indexes")).unwrap();
    let files: Vec<String> = users
        .flat_map(|u| std::fs::read_dir(u.unwrap().path()).unwrap())
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(files, [KEY]);
}

#[tokio::test]
async fn a_removed_result_is_gone() {
    let s = DevServer::start().await;
    assert!(put(&s, ALICE, 0, b"x").await);
    assert_eq!(delete(&s, ALICE).await, 204);
    assert_eq!(get(&s, ALICE).await.status(), 404);
    assert_eq!(list(&s, ALICE).await, Vec::<Value>::new());
    assert_eq!(delete(&s, ALICE).await, 204);

    // what was read before it was removed does not bring it back
    assert!(!put(&s, ALICE, 60_000, b"from before").await);
    assert_eq!(get(&s, ALICE).await.status(), 404);
    assert!(put(&s, ALICE, 0, b"read again").await);
    assert_eq!(body(&s, ALICE).await, b"read again");
}

#[tokio::test]
async fn a_key_is_a_hash() {
    let s = DevServer::start().await;
    let upper = KEY.to_uppercase();
    for key in ["abc", "..%2F..%2Fpinohub.db", upper.as_str()] {
        for method in [Method::GET, Method::DELETE, Method::PUT] {
            let res = req(
                &s,
                method.clone(),
                ALICE,
                &format!("/api/indexes/{key}?age_ms=0"),
            )
            .body("x")
            .send()
            .await
            .unwrap();
            assert_eq!(res.status(), 400, "{method} {key}");
        }
    }
    assert!(s.dir.path().join("pinohub.db").is_file());
}
