//! Load one task-local lesson without changing ordinary skill resolution.
use super::{Binding, check_origin, status};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
};
use mjx_skills::Catalog;
use mjx_task_store::SkillLock;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    version: i64,
    digest: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    binding: String,
    skill: String,
    pin: Option<Expected>,
}

pub(super) async fn load(
    State(scope): State<Binding>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Result<impl IntoResponse, StatusCode> {
    check_origin(&scope, &headers)?;
    if request.binding != scope.generation {
        return Err(StatusCode::PRECONDITION_FAILED);
    }
    let library = scope.skills.ok_or(StatusCode::CONFLICT)?;
    let skill = request.skill;
    let pin = request.pin;
    let row = scope
        .task
        .lesson_revision(&skill, pin.as_ref().map(|p| p.version))
        .await
        .map_err(status)?
        .ok_or(StatusCode::CONFLICT)?;
    if pin.as_ref().is_some_and(|p| p.digest != row.digest) {
        return Err(StatusCode::CONFLICT);
    }
    let digest = row.digest.clone();
    let version = row.version;
    let overlay = row.addition.is_some();
    let lock = SkillLock {
        requested: vec![skill.clone()],
        pins: row.pins,
    };
    let (instructions, pins) = tokio::task::spawn_blocking(move || {
        let docs = library.documents(&lock)?;
        let mut catalog = Catalog::default();
        let root = &lock.requested[0];
        for (mut doc, source) in docs.into_iter().zip(&lock.pins) {
            if &source.name == root
                && let Some(text) = &row.addition
            {
                doc.push_str("\n\n");
                doc.push_str(text);
                doc.push('\n');
            }
            catalog
                .add(&source.name, &doc)
                .map_err(|_| StatusCode::CONFLICT)?;
        }
        let mut expected = lock.pins;
        expected
            .iter_mut()
            .find(|p| &p.name == root)
            .ok_or(StatusCode::CONFLICT)?
            .digest = row.digest.clone();
        let resolved = catalog.resolve(&[root]).map_err(|_| StatusCode::CONFLICT)?;
        if resolved != expected {
            return Err(StatusCode::CONFLICT);
        }
        let target = resolved
            .iter()
            .find(|p| &p.name == root)
            .ok_or(StatusCode::CONFLICT)?;
        let instructions = catalog
            .instructions(target)
            .map_err(|_| StatusCode::CONFLICT)?
            .to_owned();
        Ok::<_, StatusCode>((instructions, resolved))
    })
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
    let current = scope
        .task
        .lesson_is_current(&skill, version)
        .await
        .map_err(status)?;
    if pin.is_none() && !current {
        return Err(StatusCode::CONFLICT);
    }
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "binding":scope.generation,"skill":skill,"active":current && overlay,
            "pin":{"version":version,"digest":digest},"pins":pins,"instructions":instructions
        })),
    ))
}
