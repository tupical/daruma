//! Project-scoped body references. Archive maintenance is HTTP-only.
use super::*;
use daruma_domain::{ContentLink, ContentState};
use daruma_storage::content::ExternalLink;

#[derive(Deserialize)]
pub(super) struct SetOwner {
    kind: String,
    id: String,
    link: ExternalLink,
}

pub(super) async fn set_owner(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(input): Json<SetOwner>,
) -> Result<impl IntoResponse, ApiError> {
    let project = parse_id(project, "project")?;
    require_project_scope(&auth, Some(project))?;
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = match input.kind.as_str() {
        "document" => {
            auth.require(Capability::DocumentWrite)
                .map_err(ApiError::from_missing_cap)?;
            parse_id::<daruma_shared::DocumentId>(input.id, "document")?.to_string()
        }
        "artifact" => parse_id::<ArtifactId>(input.id, "artifact")?.to_string(),
        _ => return Err(CoreError::validation("expected document or artifact").into()),
    };
    let uri = reqwest::Url::parse(&input.link.uri)
        .map_err(|_| CoreError::validation("invalid owner URI"))?;
    if !uri.username().is_empty() || uri.password().is_some() {
        return Err(CoreError::validation("credentials are forbidden").into());
    }
    Ok(Json(
        state.documents.set_owner(project, &id, input.link).await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    cursor: Option<String>,
    limit: Option<u32>,
    dry_run: Option<bool>,
}

pub(super) async fn maintain(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path((project, action)): Path<(String, String)>,
    Json(page): Json<Page>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::Admin)
        .map_err(ApiError::from_missing_cap)?;
    let project = parse_id(project, "project")?;
    require_project_scope(&auth, Some(project))?;
    let verify = match action.as_str() {
        "prepare" => false,
        "verify" => true,
        _ => return Err(CoreError::not_found("archive action").into()),
    };
    let dry_run = verify || page.dry_run.unwrap_or(true);
    let report = state
        .documents
        .archive_page(
            project,
            page.cursor.as_deref().unwrap_or_default(),
            page.limit.unwrap_or(50),
            dry_run,
            verify,
        )
        .await?;
    Ok(Json(json!({"dry_run":dry_run,"report":report})))
}

pub(super) async fn read(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path((project, sha)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let project = parse_id(project, "project")?;
    if project_visible(&auth, Some(project)) {
        for (cap, prefix) in [
            (Capability::DocumentRead, "doc_"),
            (Capability::ProjectRead, "art_"),
        ] {
            if auth.require(cap).is_ok() {
                if let Ok(body) = state.documents.archive_body(project, &sha, prefix).await {
                    return Ok(Json(
                        json!({"sha256":sha,"content":body,"content_state":"archived"}),
                    ));
                }
            }
        }
    }
    Err(CoreError::not_found("archive object").into())
}

pub(super) fn context_link(
    mut target: OwnerLink,
    link: Option<&ContentLink>,
    state: ContentState,
) -> OwnerLink {
    if let Some(link) = link {
        target.owner = link.owner.clone();
        target.id = link.uri.clone();
        target.version = link.version.clone();
        target.resolution = LinkResolution::Unverified;
    }
    if state == ContentState::Unavailable && (target.kind == "document" || link.is_some()) {
        target.resolution = LinkResolution::Unavailable;
    }
    target
}
