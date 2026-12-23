//! One-use review tickets bind the selected action to the exact inspected content.
//! The ticket store holds no package contents and is dropped with the server.
use super::{Binding, check_origin, skills::Library};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    routing::post,
};
use mjx_task_store::package::{BotPackage, MAX_BYTES, PackageError};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Default, Clone)]
struct Reviews(Arc<Mutex<HashMap<String, Review>>>);
struct Review {
    digest: String,
    export_revision: Option<i64>,
    expires: Instant,
}

impl Reviews {
    fn issue(&self, package: &BotPackage, revision: Option<i64>) -> Result<String, StatusCode> {
        let mut reviews = self.0.lock().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let now = Instant::now();
        reviews.retain(|_, item| item.expires > now);
        if reviews.len() >= 64 {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let ticket = uuid::Uuid::new_v4().to_string();
        reviews.insert(
            ticket.clone(),
            Review {
                digest: package.digest().into(),
                export_revision: revision,
                expires: now + Duration::from_secs(300),
            },
        );
        Ok(ticket)
    }

    fn consume(&self, ticket: &str, digest: &str, revision: Option<i64>) -> Result<(), StatusCode> {
        let mut reviews = self.0.lock().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let item = reviews.get(ticket).ok_or(StatusCode::CONFLICT)?;
        if item.expires <= Instant::now()
            || item.digest != digest
            || item.export_revision != revision
        {
            return Err(StatusCode::CONFLICT);
        }
        reviews.remove(ticket);
        Ok(())
    }
}

pub(super) fn router() -> Router<Binding> {
    Router::new()
        .route("/api/task/package", post(handle))
        // The package itself is capped separately; JSON escaping can double its size.
        .layer(DefaultBodyLimit::max(2 * MAX_BYTES + 4096))
        .layer(Extension(Reviews::default()))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    PreviewExport {
        binding: String,
        revision: i64,
    },
    Export {
        binding: String,
        revision: i64,
        ticket: String,
        digest: String,
    },
    PreviewImport {
        binding: String,
        package: String,
    },
    Install {
        binding: String,
        package: String,
        ticket: String,
        digest: String,
    },
}

fn error(err: PackageError) -> StatusCode {
    match err {
        PackageError::Oversize => StatusCode::PAYLOAD_TOO_LARGE,
        PackageError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
        PackageError::Changed | PackageError::Lock => StatusCode::CONFLICT,
        _ => StatusCode::UNPROCESSABLE_ENTITY,
    }
}

async fn handle(
    State(scope): State<Binding>,
    Extension(reviews): Extension<Reviews>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    check_origin(&scope, &headers)?;
    let (binding, revision, input, confirmation) = match request {
        Request::PreviewExport { binding, revision } => (binding, Some(revision), None, None),
        Request::Export {
            binding,
            revision,
            ticket,
            digest,
        } => (binding, Some(revision), None, Some((ticket, digest))),
        Request::PreviewImport { binding, package } => (binding, None, Some(package), None),
        Request::Install {
            binding,
            package,
            ticket,
            digest,
        } => (binding, None, Some(package), Some((ticket, digest))),
    };
    if binding != scope.generation {
        return Err(StatusCode::PRECONDITION_FAILED);
    }
    let source = if let Some(expected) = revision {
        Some(
            scope
                .task
                .bot(None)
                .await
                .map_err(super::status)?
                .filter(|b| !b.archived && b.revision == expected)
                .ok_or(StatusCode::CONFLICT)?,
        )
    } else {
        None
    };
    let library = scope.skills.clone();
    let (package, bytes, compatible) = tokio::task::spawn_blocking(move || {
        let bytes = match (source, input) {
            (Some(bot), None) => {
                let documents = match &bot.definition.skills {
                    None => Vec::new(),
                    Some(lock) => library
                        .as_ref()
                        .ok_or(StatusCode::CONFLICT)?
                        .documents(lock)?,
                };
                BotPackage::export(&bot, &documents).map_err(error)?
            }
            (None, Some(text)) => text.into_bytes(),
            _ => return Err(StatusCode::BAD_REQUEST),
        };
        let package = BotPackage::inspect(&bytes).map_err(error)?;
        let compatible = match &package.definition().skills {
            Some(lock) if revision.is_none() => library
                .as_ref()
                .is_some_and(|lib| lib.checked(&lock.requested, &lock.pins).is_ok()),
            _ => true,
        };
        Ok((package, bytes, compatible))
    })
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
    let result = if let Some((ticket, digest)) = confirmation {
        if !compatible || digest != package.digest() {
            return Err(StatusCode::CONFLICT);
        }
        reviews.consume(&ticket, &digest, revision)?;
        if revision.is_some() {
            json!({"package":String::from_utf8(bytes).map_err(|_|StatusCode::UNPROCESSABLE_ENTITY)?})
        } else {
            let installed = scope
                .task
                .install_package(
                    package,
                    &digest,
                    scope.skills.as_deref().map(Library::catalog),
                )
                .await
                .map_err(error)?;
            json!({"id":installed.id,"revision":installed.revision})
        }
    } else {
        let ticket = if compatible {
            Some(reviews.issue(&package, revision)?)
        } else {
            None
        };
        json!({"definition":package.definition(),"documents":package.documents(),"digest":package.digest(),"compatible":compatible,"ticket":ticket,"grants":[]})
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)))
}
