//! Files that came in through the gateway's upload service (`uploads` on the Bifrost gateway). An AI client asks
//! `uploads.link_maken` for a one-time link, puts the file there with curl and hands EB MCP the `upload_id`; EB MCP
//! fetches the file on the internal network. So a receipt or statement no longer has to be typed out in base64.
//!
//! Configured by the environment of the headless server:
//! - `EB_MCP_UPLOADS_URL`, for example `http://uploads:8090`
//! - `EB_MCP_UPLOADS_TOKEN`, the token for doel `eboekhouden` there (`UPLOADS_TOKEN_EBOEKHOUDEN`)
//!
//! Without them a tool given an `upload_id` says so instead of guessing.

use base64::Engine;

/// The web app's own limit, as for a file by path or in base64.
const MAX: u64 = 5120 * 1024;

/// A fetched upload: the name it was uploaded under, the bytes in base64 (what the existing file checks take),
/// and the upload service's sha256 of the bytes for the approval.
#[derive(Debug)]
pub(crate) struct Fetched {
    pub naam: String,
    pub base64: String,
    pub sha256: String,
}

impl Fetched {
    /// The approval line for the file: the upload id and the start of its hash, so the yes covers this file.
    pub fn line(&self, id: &str) -> String {
        format!(
            "{id} (sha256 {})",
            &self.sha256[..self.sha256.len().min(12)]
        )
    }
}

/// Exactly one source: a path, base64 or an upload id.
pub(crate) fn only_one(
    pad: Option<&str>,
    inhoud: Option<&str>,
    upload_id: Option<&str>,
) -> Result<(), String> {
    let given = [pad, inhoud, upload_id]
        .iter()
        .filter(|v| v.is_some_and(|s| !s.trim().is_empty()))
        .count();
    if given > 1 {
        return Err("Geef het bestand op één manier mee: een pad, base64 of een upload_id, niet meer dan één".into());
    }
    Ok(())
}

fn config() -> Result<(String, String), String> {
    let url = std::env::var("EB_MCP_UPLOADS_URL").unwrap_or_default();
    let token = std::env::var("EB_MCP_UPLOADS_TOKEN").unwrap_or_default();
    if url.trim().is_empty() || token.trim().is_empty() {
        return Err("Deze EB MCP heeft geen uploaddienst (EB_MCP_UPLOADS_URL en EB_MCP_UPLOADS_TOKEN ontbreken); geef het bestand met een pad of in base64".into());
    }
    Ok((
        url.trim().trim_end_matches('/').to_owned(),
        token.trim().to_owned(),
    ))
}

/// Fetches upload `id` for doel eboekhouden.
pub(crate) async fn fetch(id: &str) -> Result<Fetched, String> {
    let id = id.trim();
    if !id.starts_with("up_")
        || id.len() > 40
        || !id[3..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "{id} is geen upload_id: dat begint met up_ en komt uit uploads.link_maken"
        ));
    }
    let (base, token) = config()?;
    let answer = reqwest::Client::new()
        .get(format!("{base}/files/{id}"))
        .bearer_auth(token)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("De uploaddienst is niet bereikbaar: {e}"))?;
    let status = answer.status();
    if !status.is_success() {
        let text = answer.text().await.unwrap_or_default();
        return Err(if text.trim().is_empty() {
            format!("De uploaddienst gaf {status} voor {id}")
        } else {
            text.trim().to_owned()
        });
    }
    let header = |name: &str| {
        answer
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    let naam = percent_decode(&header("x-upload-naam"));
    let sha256 = header("x-upload-sha256");
    if answer.content_length().is_some_and(|n| n > MAX) {
        return Err(
            "Het bestand is groter dan 5 MB; dat neemt het digitaal archief niet aan".into(),
        );
    }
    let bytes = answer
        .bytes()
        .await
        .map_err(|e| format!("Het bestand kwam niet heel binnen van de uploaddienst: {e}"))?;
    if bytes.len() as u64 > MAX {
        return Err(
            "Het bestand is groter dan 5 MB; dat neemt het digitaal archief niet aan".into(),
        );
    }
    if naam.is_empty() {
        return Err("De uploaddienst gaf geen bestandsnaam mee".into());
    }
    Ok(Fetched {
        naam,
        base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        sha256,
    })
}

/// `encodeURIComponent` undone, for the name header. Invalid sequences stay as they are.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_the_name_header() {
        assert_eq!(
            percent_decode("Apple%20factuur%20%C3%A9.pdf"),
            "Apple factuur é.pdf"
        );
        assert_eq!(percent_decode("bon.pdf"), "bon.pdf");
        assert_eq!(percent_decode("100%25"), "100%");
        assert_eq!(percent_decode("half%2"), "half%2");
    }

    #[test]
    fn takes_one_source_only() {
        assert!(only_one(None, None, Some("up_x")).is_ok());
        assert!(only_one(Some("/tmp/a.pdf"), None, None).is_ok());
        assert!(
            only_one(Some("/tmp/a.pdf"), None, Some("up_x"))
                .unwrap_err()
                .contains("één manier")
        );
        assert!(only_one(None, Some("AAAA"), Some("up_x")).is_err());
    }

    #[tokio::test]
    async fn fetches_an_upload_with_its_name_and_passes_refusals_on() {
        use axum::{http::StatusCode, routing::get};
        assert!(
            fetch("../etc")
                .await
                .unwrap_err()
                .contains("geen upload_id")
        );
        let app = axum::Router::new()
            .route(
                "/files/up_goed",
                get(|headers: axum::http::HeaderMap| async move {
                    let ok = headers.get("authorization").and_then(|v| v.to_str().ok())
                        == Some("Bearer geheim");
                    let b = axum::response::Response::builder();
                    if !ok {
                        return b
                            .status(StatusCode::UNAUTHORIZED)
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    b.header("x-upload-naam", "Apple%20factuur.pdf")
                        .header("x-upload-sha256", "e1d8b2f95c037fcd5b8f")
                        .body(axum::body::Body::from("%PDF-1.7 bon"))
                        .unwrap()
                }),
            )
            .route(
                "/files/up_weg",
                get(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        "Geen upload up_weg voor eboekhouden: verlopen",
                    )
                }),
            );
        let app = app.fallback(|| async { StatusCode::NOT_FOUND });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // Only this test sets these.
        unsafe {
            std::env::set_var("EB_MCP_UPLOADS_URL", format!("http://127.0.0.1:{port}/"));
            std::env::set_var("EB_MCP_UPLOADS_TOKEN", "geheim");
        }
        let f = fetch("up_goed").await.unwrap();
        assert_eq!(f.naam, "Apple factuur.pdf");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&f.base64)
                .unwrap(),
            b"%PDF-1.7 bon"
        );
        assert_eq!(f.line("up_goed"), "up_goed (sha256 e1d8b2f95c03)");
        assert!(fetch("up_weg").await.unwrap_err().contains("verlopen"));
    }
}
