//! Hugging Face client against a local mock server. The answers follow the
//! shape of Hugging Face's public API; no live service is used.

use nunatakd::catalog::RepoType;
use nunatakd::providers::huggingface::{Client, HfError};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

#[tokio::test]
async fn file_lists_follow_pages_and_read_lfs_checksums() {
    let server = MockServer::start().await;
    let tree = format!("/api/models/org/model/tree/{COMMIT}");
    let page2 = format!(
        "{}{tree}?recursive=true&expand=false&cursor=abc",
        server.uri()
    );
    Mock::given(method("GET"))
        .and(path(tree.clone()))
        .and(query_param("cursor", "abc"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            r#"[{{"type":"file","oid":"{o}","size":135,"path":"weights/model.safetensors",
                 "lfs":{{"oid":"{s}","size":5000000000,"pointerSize":135}}}}]"#,
            o = "b".repeat(40),
            s = "C".repeat(64),
        )))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(tree))
        .and(query_param("recursive", "true"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", format!("<{page2}>; rel=\"next\"").as_str())
                .set_body_string(format!(
                    r#"[{{"type":"directory","oid":"{o}","size":0,"path":"weights"}},
                        {{"type":"file","oid":"{o}","size":42,"path":"config.json"}}]"#,
                    o = "a".repeat(40),
                )),
        )
        .mount(&server)
        .await;

    let client = Client::new(&server.uri()).unwrap();
    let files = client
        .files(RepoType::Model, "org/model", COMMIT)
        .await
        .unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].path, "config.json");
    assert_eq!(files[0].sha256, None);
    assert_eq!(files[1].path, "weights/model.safetensors");
    assert_eq!(
        files[1].size, 5_000_000_000,
        "the LFS size, not the pointer's"
    );
    assert_eq!(files[1].sha256.as_deref(), Some("c".repeat(64).as_str()));
}

#[tokio::test]
async fn revisions_resolve_and_tokens_are_sent() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/datasets/org/data/revision/main"))
        .and(header("authorization", "Bearer hf_test"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(format!(r#"{{"sha":"{COMMIT}","id":"org/data"}}"#)),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/datasets/org/data/revision/main"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    let anonymous = Client::new(&server.uri()).unwrap();
    let err = anonymous
        .resolve(RepoType::Dataset, "org/data", "main")
        .await
        .unwrap_err();
    assert!(matches!(err, HfError::Gated), "{err:?}");

    let with_token = Client::new(&server.uri())
        .unwrap()
        .with_token(Some("hf_test".into()));
    assert_eq!(
        with_token
            .resolve(RepoType::Dataset, "org/data", "main")
            .await
            .unwrap(),
        COMMIT
    );

    let err = anonymous
        .files(RepoType::Model, "org/none", COMMIT)
        .await
        .unwrap_err();
    assert!(matches!(err, HfError::NotFound), "{err:?}");
}

#[tokio::test]
async fn pages_on_other_servers_are_not_followed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/api/models/org/model/tree/{COMMIT}")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", "<https://elsewhere.test/steal>; rel=\"next\"")
                .set_body_string("[]"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = Client::new(&server.uri()).unwrap();
    assert!(
        client
            .files(RepoType::Model, "org/model", COMMIT)
            .await
            .unwrap()
            .is_empty()
    );
}
