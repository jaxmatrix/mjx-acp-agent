//! Only packages present at operator startup can be loaded. The browser's
//! lock is an expectation, never authority to select files on disk.
use super::{Binding, check_origin};
use anyhow::{Result, ensure};
use axum::{
    Extension, Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    routing::post,
};
use mjx_skills::{Catalog, Pin};
use serde::Deserialize;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) struct Library {
    root: PathBuf,
    catalog: Catalog,
}

impl Library {
    pub(crate) fn open(root: &Path, workspaces: &[PathBuf], web: &Path) -> Result<Self> {
        let path = root.canonicalize()?;
        for served in workspaces
            .iter()
            .map(PathBuf::as_path)
            .chain(web.try_exists()?.then_some(web))
        {
            let served = served.canonicalize()?;
            ensure!(
                !path.starts_with(&served) && !served.starts_with(&path),
                "skill directory must be separate from workspace and web roots"
            );
        }
        Ok(Self {
            root: path,
            catalog: Catalog::discover(root)?,
        })
    }

    pub(super) fn router(self: Arc<Self>) -> Router<Binding> {
        Router::new()
            .route("/api/task/skills", post(handle))
            .layer(Extension(self))
    }

    pub(super) fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub(super) fn documents(
        &self,
        lock: &mjx_task_store::SkillLock,
    ) -> Result<Vec<String>, StatusCode> {
        let roots: Vec<_> = lock.requested.iter().map(String::as_str).collect();
        if self
            .catalog
            .resolve(&roots)
            .map_err(|_| StatusCode::CONFLICT)?
            != lock.pins
        {
            return Err(StatusCode::CONFLICT);
        }
        Catalog::documents_locked(&self.root, &roots, &lock.pins).map_err(|_| StatusCode::CONFLICT)
    }

    pub(super) fn checked(
        &self,
        requested: &[String],
        expected: &[Pin],
    ) -> Result<Vec<String>, StatusCode> {
        if requested.is_empty() || requested.len() > 64 || expected.len() > 64 {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let roots: Vec<_> = requested.iter().map(String::as_str).collect();
        if self
            .catalog
            .resolve(&roots)
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?
            != expected
        {
            return Err(StatusCode::CONFLICT);
        }
        Catalog::load_locked(&self.root, &roots, expected).map_err(|_| StatusCode::CONFLICT)
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Request {
    Index {},
    Resolve {
        binding: String,
        requested: Vec<String>,
    },
    Load {
        binding: String,
        requested: Vec<String>,
        pins: Vec<Pin>,
    },
}

async fn handle(
    State(scope): State<Binding>,
    Extension(library): Extension<Arc<Library>>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    check_origin(&scope, &headers)?;
    let binding = scope.generation;
    let response = |data| ([(header::CACHE_CONTROL, "no-store")], Json(data));
    let (generation, requested, expected) = match request {
        Request::Index {} => {
            return Ok(response(
                json!({"binding":binding,"skills":library.catalog.index()}),
            ));
        }
        Request::Resolve { binding, requested } => (binding, requested, None),
        Request::Load {
            binding,
            requested,
            pins,
        } => (binding, requested, Some(pins)),
    };
    if generation != binding {
        return Err(StatusCode::PRECONDITION_FAILED);
    }
    if requested.is_empty() || requested.len() > 64 {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let data = tokio::task::spawn_blocking(move || {
        if let Some(expected) = expected {
            let instructions = library.checked(&requested, &expected)?;
            return Ok(json!({"binding":binding,"instructions":instructions}));
        }
        let roots: Vec<_> = requested.iter().map(String::as_str).collect();
        let pins = library
            .catalog
            .resolve(&roots)
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        if pins.len() > 64 {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        Ok(json!({"binding":binding,"pins":pins}))
    })
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
    Ok(response(data))
}
