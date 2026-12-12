//! Authenticated uploads are available only on disposable writable snapshots.
use super::*;
use axum::extract::{FromRequest, Multipart, Request};

pub(super) const MAX_KIT: usize = 16 * 1024 * 1024;
const MAX_APP: usize = 0x1c0000;

pub(super) async fn upload(
    state: Snapshot,
    headers: HeaderMap,
    request: Request,
    installer: bool,
) -> Response {
    // Check the administrator before collecting a large file and repeat the
    // check inside the write transaction in case the session was revoked.
    let access = protected(
        state.clone(),
        Method::GET,
        headers.clone(),
        None,
        Operation::UploadPermit,
    )
    .await;
    if !access.status().is_success() {
        return access;
    }
    if !verify_origin(&headers) {
        return error(StatusCode::FORBIDDEN, "Недопустимый источник запроса");
    }
    let limit = if installer { MAX_KIT } else { MAX_APP };
    let missing = || {
        invalid(vec![
            json!({"type":"missing","loc":["body","file"],"msg":"Field required","input":null}),
        ])
    };
    let Ok(mut fields) = Multipart::from_request(request, &state).await else {
        return missing();
    };
    let mut file = None;
    loop {
        let mut field = match fields.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => return error(err.status(), "Ошибка чтения формы"),
        };
        if field.name() != Some("file") || field.file_name().is_none() {
            continue;
        }
        let mut data = Vec::new();
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    let take = chunk.len().min(limit + 1 - data.len());
                    data.extend_from_slice(&chunk[..take]);
                    if data.len() > limit {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => return error(err.status(), "Ошибка чтения файла"),
            }
        }
        file = Some(Bytes::from(data));
        if file.as_ref().is_some_and(|f| f.len() > limit) {
            break;
        }
    }
    let Some(bytes) = file else { return missing() };
    admin_write(state, headers, bytes, AdminWrite::Upload(installer)).await
}

pub(super) async fn bundle(
    State(state): State<Snapshot>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    protected(state, method, headers, None, Operation::Bundle(None)).await
}
pub(super) async fn download(
    State(state): State<Snapshot>,
    method: Method,
    headers: HeaderMap,
    axum::extract::Path((version, target)): axum::extract::Path<(String, String)>,
) -> Response {
    protected(
        state,
        method,
        headers,
        None,
        Operation::Bundle(Some((version, target))),
    )
    .await
}
