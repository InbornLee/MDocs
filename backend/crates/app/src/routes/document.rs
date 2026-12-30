//! Document CRUD, content reads, and optimistic-locked saves.

use axum::{
    extract::{Path, Query, State},
    routing::get,
    Extension, Json, Router,
};
use chrono::{DateTime, Utc};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, Set};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::entities::{commit, commit_doc, doc_alias, doc_version, document, link_edge, user};
use crate::error::{AppError, AppResult};
use crate::services::{auth::CurrentUser, diff, doc_write, perm, perm::Role, search, vcs};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{slug}/docs", get(list_docs).post(create_doc))
        .route(
            "/api/projects/{slug}/docs/{doc_id}/content",
            get(get_doc_content),
        )
        .route("/api/projects/{slug}/tags", get(list_tags))
        .route(
            "/api/projects/{slug}/docs/{doc_id}",
            axum::routing::put(save_doc)
                .patch(move_doc)
                .delete(delete_doc),
        )
        .route(
            "/api/projects/{slug}/docs/{doc_id}/history",
            get(doc_history),
        )
        .route("/api/projects/{slug}/docs/{doc_id}/diff", get(doc_diff))
        .route(
            "/api/projects/{slug}/docs/{doc_id}/revert",
            axum::routing::post(revert_doc),
        )
        .route(
            "/api/projects/{slug}/docs/{doc_id}/publish",
            axum::routing::patch(set_published),
        )
        .route("/api/projects/{slug}/search", get(search_docs))
        .route("/api/projects/{slug}/links", get(get_links))
}

#[derive(Deserialize)]
pub struct BranchQuery {
    pub branch: Option<String>,
}

#[derive(Serialize)]
struct DocListItem {
    id: Uuid,
    path: String,
    title: String,
    published: bool,
    version_id: Option<Uuid>,
    updated_at: DateTime<Utc>,
    size_bytes: i64,
    /// 改名 / 移动前用过的路径（旧链接和旧书签靠它继续解析）
    aliases: Vec<String>,
}

#[derive(Serialize)]
struct BranchInfo {
    id: Uuid,
    name: String,
    is_default: bool,
}

#[derive(Serialize)]
struct DocsDto {
    branch: BranchInfo,
    docs: Vec<DocListItem>,
}

async fn list_docs(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path(slug): Path<String>,
    Query(q): Query<BranchQuery>,
) -> AppResult<Json<DocsDto>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Public).await?;
    let br = vcs::resolve_branch(&state.db, &proj, q.branch.as_deref()).await?;

    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let states = vcs::branch_doc_states(&state.db, &graph, br.head_commit_id).await?;
    let alive: Vec<(Uuid, Option<Uuid>)> = states
        .values()
        .filter(|s| s.change_type != "deleted")
        .map(|s| (s.document_id, s.version_id))
        .collect();

    if alive.is_empty() {
        return Ok(Json(DocsDto {
            branch: BranchInfo {
                id: br.id,
                name: br.name,
                is_default: br.is_default,
            },
            docs: vec![],
        }));
    }

    let doc_ids: Vec<Uuid> = alive.iter().map(|(id, _)| *id).collect();
    let alias_rows = doc_alias::Entity::find()
        .filter(doc_alias::Column::ProjectId.eq(proj.id))
        .filter(doc_alias::Column::DocumentId.is_in(doc_ids.clone()))
        .all(&state.db)
        .await?;
    let mut aliases_by_doc: std::collections::HashMap<Uuid, Vec<String>> =
        std::collections::HashMap::new();
    for a in alias_rows {
        aliases_by_doc
            .entry(a.document_id)
            .or_default()
            .push(a.path);
    }
    for paths in aliases_by_doc.values_mut() {
        paths.sort();
    }
    let docs = document::Entity::find()
        .filter(document::Column::ProjectId.eq(proj.id))
        .filter(document::Column::Id.is_in(doc_ids))
        .all(&state.db)
        .await?;
    let by_id: std::collections::HashMap<Uuid, document::Model> =
        docs.into_iter().map(|d| (d.id, d)).collect();

    let ver_ids: Vec<Uuid> = alive.iter().filter_map(|(_, v)| *v).collect();
    let sizes: std::collections::HashMap<Uuid, i32> = if ver_ids.is_empty() {
        Default::default()
    } else {
        doc_version::Entity::find()
            .filter(doc_version::Column::Id.is_in(ver_ids))
            .all(&state.db)
            .await?
            .into_iter()
            .map(|v| (v.id, v.size_bytes))
            .collect()
    };

    let mut items: Vec<DocListItem> = Vec::with_capacity(alive.len());
    for (doc_id, version_id) in alive {
        let Some(d) = by_id.get(&doc_id) else {
            continue;
        };
        items.push(DocListItem {
            id: d.id,
            path: d.path.clone(),
            title: d.title.clone(),
            published: d.published,
            version_id,
            updated_at: states
                .get(&doc_id)
                .map(|s| s.updated_at)
                .unwrap_or(d.updated_at),
            size_bytes: version_id.and_then(|v| sizes.get(&v).copied()).unwrap_or(0) as i64,
            aliases: aliases_by_doc.get(&doc_id).cloned().unwrap_or_default(),
        });
    }
    items.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Json(DocsDto {
        branch: BranchInfo {
            id: br.id,
            name: br.name,
            is_default: br.is_default,
        },
        docs: items,
    }))
}

#[derive(Deserialize)]
struct CreateDocReq {
    path: String,
    content: String,
    branch: Option<String>,
    message: Option<String>,
}

async fn create_doc(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path(slug): Path<String>,
    Json(req): Json<CreateDocReq>,
) -> AppResult<Json<serde_json::Value>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Editor).await?;
    let br = vcs::resolve_branch(&state.db, &proj, req.branch.as_deref()).await?;
    let out = doc_write::create(
        &state,
        &proj,
        &br,
        &req.path,
        &req.content,
        cur.id,
        req.message.as_deref(),
    )
    .await?;
    Ok(Json(serde_json::json!({
        "id": out.doc_id,
        "path": out.path,
        "title": out.title,
        "version_id": out.version_id,
        "commit_id": out.commit_id,
    })))
}

#[derive(Serialize)]
struct DocContentDto {
    id: Uuid,
    path: String,
    title: String,
    content: String,
    version_id: Uuid,
    commit_id: Uuid,
    size_bytes: i32,
    updated_at: DateTime<Utc>,
    tags: Vec<String>,
    description: Option<String>,
}

async fn list_tags(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path(slug): Path<String>,
    Query(q): Query<BranchQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Public).await?;
    let br = vcs::resolve_branch(&state.db, &proj, q.branch.as_deref()).await?;
    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let states = vcs::branch_doc_states(&state.db, &graph, br.head_commit_id).await?;
    let version_ids: Vec<Uuid> = states
        .values()
        .filter(|s| s.change_type != "deleted")
        .filter_map(|s| s.version_id)
        .collect();
    let tags = crate::services::metadata::tag_counts(&state.db, &version_ids).await?;
    Ok(Json(serde_json::json!({
        "tags": tags
            .into_iter()
            .map(|(tag, count)| serde_json::json!({ "tag": tag, "count": count }))
            .collect::<Vec<_>>()
    })))
}

async fn get_doc_content(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path((slug, doc_id)): Path<(String, Uuid)>,
    Query(q): Query<BranchQuery>,
) -> AppResult<Json<DocContentDto>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Public).await?;
    let br = vcs::resolve_branch(&state.db, &proj, q.branch.as_deref()).await?;
    let doc = doc_write::load_doc(&state.db, &proj, doc_id).await?;

    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let st = vcs::doc_state(&state.db, &graph, br.head_commit_id, doc_id)
        .await?
        .filter(|s| s.change_type != "deleted")
        .ok_or_else(|| AppError::NotFound("document not on this branch".into()))?;
    let Some(version_id) = st.version_id else {
        return Err(AppError::NotFound("document has no content".into()));
    };
    let ver = doc_version::Entity::find_by_id(version_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::Internal("version missing".into()))?;

    let mut tags_map = crate::services::metadata::tags_for_versions(&state.db, &[ver.id]).await?;
    let mut desc_map =
        crate::services::metadata::descriptions_for_versions(&state.db, &[ver.id]).await?;

    Ok(Json(DocContentDto {
        id: doc.id,
        path: doc.path,
        title: doc.title,
        content: ver.content,
        version_id: ver.id,
        commit_id: st.commit_id,
        size_bytes: ver.size_bytes,
        updated_at: st.updated_at,
        tags: tags_map.remove(&ver.id).unwrap_or_default(),
        description: desc_map.remove(&ver.id).flatten(),
    }))
}

#[derive(Deserialize)]
struct SaveDocReq {
    content: String,
    message: Option<String>,
    branch: Option<String>,
    base_version_id: Option<Uuid>,
}

async fn save_doc(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path((slug, doc_id)): Path<(String, Uuid)>,
    Json(req): Json<SaveDocReq>,
) -> AppResult<Json<serde_json::Value>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Editor).await?;
    let br = vcs::resolve_branch(&state.db, &proj, req.branch.as_deref()).await?;
    let out = doc_write::save(
        &state,
        &proj,
        &br,
        doc_id,
        cur.id,
        &req.content,
        req.message.as_deref(),
        req.base_version_id,
    )
    .await?;
    if out.unchanged {
        return Ok(Json(serde_json::json!({
            "id": doc_id,
            "version_id": out.version_id,
            "commit_id": out.commit_id,
            "unchanged": true,
        })));
    }
    Ok(Json(serde_json::json!({
        "id": doc_id,
        "version_id": out.version_id,
        "commit_id": out.commit_id,
        "updated_at": out.updated_at,
    })))
}

#[derive(Deserialize)]
struct MoveDocReq {
    new_path: String,
    branch: Option<String>,
    message: Option<String>,
}

async fn move_doc(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path((slug, doc_id)): Path<(String, Uuid)>,
    Json(req): Json<MoveDocReq>,
) -> AppResult<Json<serde_json::Value>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Editor).await?;
    let br = vcs::resolve_branch(&state.db, &proj, req.branch.as_deref()).await?;
    let out = doc_write::move_doc(
        &state,
        &proj,
        &br,
        doc_id,
        &req.new_path,
        cur.id,
        req.message.as_deref(),
    )
    .await?;
    if out.unchanged {
        return Ok(Json(serde_json::json!({
            "id": doc_id,
            "path": out.path,
            "unchanged": true,
        })));
    }
    Ok(Json(serde_json::json!({
        "id": doc_id,
        "path": out.path,
        "commit_id": out.commit_id,
        "assets": out.assets,
    })))
}

async fn delete_doc(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path((slug, doc_id)): Path<(String, Uuid)>,
    Query(q): Query<BranchQuery>,
) -> AppResult<Json<serde_json::Value>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Editor).await?;
    let br = vcs::resolve_branch(&state.db, &proj, q.branch.as_deref()).await?;
    let out = doc_write::delete(&state, &proj, &br, doc_id, cur.id, None).await?;
    Ok(Json(serde_json::json!({
        "id": doc_id,
        "commit_id": out.commit_id,
    })))
}

// ---------- version history / diff / revert ----------

#[derive(Serialize)]
struct RevisionDto {
    commit_id: Uuid,
    message: String,
    commit_type: String,
    author: String,
    created_at: DateTime<Utc>,
    change_type: String,
    version_id: Option<Uuid>,
    size_bytes: i64,
    /// true when this revision is the live one on the requested branch
    current: bool,
}

async fn doc_history(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path((slug, doc_id)): Path<(String, Uuid)>,
    Query(q): Query<BranchQuery>,
) -> AppResult<Json<Vec<RevisionDto>>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Public).await?;
    let br = vcs::resolve_branch(&state.db, &proj, q.branch.as_deref()).await?;
    doc_write::load_doc(&state.db, &proj, doc_id).await?;

    let Some(head) = br.head_commit_id else {
        return Ok(Json(vec![]));
    };
    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let chain = graph.chain(head);
    let pos: std::collections::HashMap<Uuid, usize> =
        chain.iter().enumerate().map(|(i, id)| (*id, i)).collect();

    let cds = commit_doc::Entity::find()
        .filter(commit_doc::Column::DocumentId.eq(doc_id))
        .filter(commit_doc::Column::CommitId.is_in(chain))
        .all(&state.db)
        .await?;
    if cds.is_empty() {
        return Ok(Json(vec![]));
    }

    let commit_ids: Vec<Uuid> = cds.iter().map(|c| c.commit_id).collect();
    let commits = commit::Entity::find()
        .filter(commit::Column::Id.is_in(commit_ids))
        .all(&state.db)
        .await?;
    let by_id: std::collections::HashMap<Uuid, commit::Model> =
        commits.into_iter().map(|c| (c.id, c)).collect();

    let author_ids: Vec<Uuid> = by_id.values().map(|c| c.author_id).collect();
    let users = user::Entity::find()
        .filter(user::Column::Id.is_in(author_ids))
        .all(&state.db)
        .await?;
    let by_user: std::collections::HashMap<Uuid, user::Model> =
        users.into_iter().map(|u| (u.id, u)).collect();

    let ver_ids: Vec<Uuid> = cds.iter().filter_map(|c| c.version_id).collect();
    let sizes: std::collections::HashMap<Uuid, i32> = if ver_ids.is_empty() {
        Default::default()
    } else {
        doc_version::Entity::find()
            .filter(doc_version::Column::Id.is_in(ver_ids))
            .all(&state.db)
            .await?
            .into_iter()
            .map(|v| (v.id, v.size_bytes))
            .collect()
    };

    let current_commit = vcs::doc_state(&state.db, &graph, Some(head), doc_id)
        .await?
        .map(|s| s.commit_id);

    let mut out: Vec<RevisionDto> = cds
        .into_iter()
        .map(|cd| {
            let c = by_id.get(&cd.commit_id);
            let author = c
                .and_then(|c| by_user.get(&c.author_id))
                .map(|u| {
                    if u.display_name.is_empty() {
                        u.username.clone()
                    } else {
                        u.display_name.clone()
                    }
                })
                .unwrap_or_default();
            RevisionDto {
                commit_id: cd.commit_id,
                message: c.map(|c| c.message.clone()).unwrap_or_default(),
                commit_type: c.map(|c| c.commit_type.clone()).unwrap_or_default(),
                author,
                created_at: c.map(|c| c.created_at).unwrap_or_default(),
                change_type: cd.change_type.clone(),
                version_id: cd.version_id,
                size_bytes: cd
                    .version_id
                    .and_then(|v| sizes.get(&v).copied())
                    .unwrap_or(0) as i64,
                current: Some(cd.commit_id) == current_commit,
            }
        })
        .collect();
    // chain index 0 is the head => ascending order yields newest first
    out.sort_by_key(|r| pos.get(&r.commit_id).copied().unwrap_or(usize::MAX));
    Ok(Json(out))
}

/// Content of a document as recorded by a specific commit (None => absent/deleted).
#[derive(Deserialize)]
struct DiffQuery {
    branch: Option<String>,
    from: Option<Uuid>,
    to: Option<Uuid>,
    context: Option<usize>,
}

#[derive(Serialize)]
struct DiffDto {
    branch: String,
    from_commit: Option<Uuid>,
    to_commit: Option<Uuid>,
    from_label: String,
    to_label: String,
    has_changes: bool,
    diff: String,
    old_content: String,
    new_content: String,
}

async fn doc_diff(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path((slug, doc_id)): Path<(String, Uuid)>,
    Query(q): Query<DiffQuery>,
) -> AppResult<Json<DiffDto>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Public).await?;
    let br = vcs::resolve_branch(&state.db, &proj, q.branch.as_deref()).await?;
    doc_write::load_doc(&state.db, &proj, doc_id).await?;

    let old_content = match q.from {
        Some(c) => doc_write::content_at_commit(&state.db, doc_id, c)
            .await?
            .unwrap_or_default(),
        None => String::new(),
    };
    let new_content = match q.to {
        Some(c) => doc_write::content_at_commit(&state.db, doc_id, c)
            .await?
            .unwrap_or_default(),
        None => {
            let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
            let st = vcs::doc_state(&state.db, &graph, br.head_commit_id, doc_id).await?;
            match st.and_then(|s| s.version_id) {
                Some(vid) => doc_version::Entity::find_by_id(vid)
                    .one(&state.db)
                    .await?
                    .map(|v| v.content)
                    .unwrap_or_default(),
                None => String::new(),
            }
        }
    };

    let ctx = q.context.unwrap_or(3).min(20);
    let text = diff::unified(&old_content, &new_content, ctx);
    Ok(Json(DiffDto {
        branch: br.name,
        from_commit: q.from,
        to_commit: q.to,
        from_label: doc_write::short_id(q.from),
        to_label: doc_write::short_id(q.to),
        has_changes: !text.is_empty(),
        diff: text,
        old_content,
        new_content,
    }))
}

// ---------- 全文检索 ----------

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    branch: Option<String>,
    /// 最多返回多少条命中（默认 50，上限 200）
    limit: Option<usize>,
}

#[derive(Serialize)]
struct SearchDto {
    branch: BranchInfo,
    query: String,
    /// 全部命中数，可能大于返回的条数
    total: usize,
    truncated: bool,
    hits: Vec<search::Hit>,
}

/// 在当前分支的所有文档正文里做大小写不敏感的字面量检索。
async fn search_docs(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path(slug): Path<String>,
    Query(q): Query<SearchQuery>,
) -> AppResult<Json<SearchDto>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Public).await?;
    let br = vcs::resolve_branch(&state.db, &proj, q.branch.as_deref()).await?;
    let branch = BranchInfo {
        id: br.id,
        name: br.name.clone(),
        is_default: br.is_default,
    };

    let term = q.q.trim();
    if term.is_empty() {
        return Err(AppError::BadRequest("检索词不能为空".into()));
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 200);

    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let states = vcs::branch_doc_states(&state.db, &graph, br.head_commit_id).await?;
    let alive: Vec<(Uuid, Uuid)> = states
        .values()
        .filter(|s| s.change_type != "deleted")
        .filter_map(|s| s.version_id.map(|v| (s.document_id, v)))
        .collect();

    let (total, hits, truncated) = if alive.is_empty() {
        (0, vec![], false)
    } else {
        let doc_ids: Vec<Uuid> = alive.iter().map(|(id, _)| *id).collect();
        let docs = document::Entity::find()
            .filter(document::Column::ProjectId.eq(proj.id))
            .filter(document::Column::Id.is_in(doc_ids))
            .all(&state.db)
            .await?;
        let by_id: std::collections::HashMap<Uuid, document::Model> =
            docs.into_iter().map(|d| (d.id, d)).collect();

        let ver_ids: Vec<Uuid> = alive.iter().map(|(_, v)| *v).collect();
        let contents: std::collections::HashMap<Uuid, String> = doc_version::Entity::find()
            .filter(doc_version::Column::Id.is_in(ver_ids))
            .all(&state.db)
            .await?
            .into_iter()
            .map(|v| (v.id, v.content))
            .collect();

        // 按路径排序，结果顺序稳定
        let mut ordered = alive;
        ordered.sort_by_key(|(id, _)| by_id.get(id).map(|d| d.path.clone()).unwrap_or_default());

        let mut texts: Vec<search::DocText> = Vec::new();
        for (doc_id, version_id) in ordered {
            let Some(d) = by_id.get(&doc_id) else {
                continue;
            };
            let Some(content) = contents.get(&version_id) else {
                continue;
            };
            texts.push(search::DocText {
                doc_id: d.id,
                path: &d.path,
                title: &d.title,
                content,
            });
        }
        search::run(texts, term, limit)
    };

    Ok(Json(SearchDto {
        branch,
        query: term.to_string(),
        total,
        truncated,
        hits,
    }))
}

#[derive(Deserialize)]
struct RevertReq {
    /// the commit whose document state should be restored
    commit_id: Uuid,
    branch: Option<String>,
    message: Option<String>,
}

async fn revert_doc(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path((slug, doc_id)): Path<(String, Uuid)>,
    Json(req): Json<RevertReq>,
) -> AppResult<Json<serde_json::Value>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Editor).await?;
    let br = vcs::resolve_branch(&state.db, &proj, req.branch.as_deref()).await?;
    let restored = doc_write::content_at_commit(&state.db, doc_id, req.commit_id)
        .await?
        .ok_or_else(|| {
            AppError::BadRequest(
                "revision not found for this document, or it was a deletion".into(),
            )
        })?;
    let out = doc_write::revert(
        &state,
        &proj,
        &br,
        doc_id,
        cur.id,
        &restored,
        Some(req.commit_id),
        req.message.as_deref(),
    )
    .await?;
    if out.unchanged {
        return Ok(Json(serde_json::json!({
            "id": doc_id,
            "unchanged": true,
            "version_id": out.version_id,
        })));
    }
    Ok(Json(serde_json::json!({
        "id": doc_id,
        "version_id": out.version_id,
        "commit_id": out.commit_id,
        "restored_from": req.commit_id,
        "branch": br.name,
    })))
}

// ---------- public visibility ----------

#[derive(Deserialize)]
struct PublishReq {
    published: bool,
}

/// Toggle whether a document is listed on the public site. Publishing is
/// metadata only (no commit) — content history stays untouched.
async fn set_published(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path((slug, doc_id)): Path<(String, Uuid)>,
    Json(req): Json<PublishReq>,
) -> AppResult<Json<serde_json::Value>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Editor).await?;
    let doc = doc_write::load_doc(&state.db, &proj, doc_id).await?;

    let mut am: document::ActiveModel = doc.into_active_model();
    am.published = Set(req.published);
    am.updated_at = Set(Utc::now());
    let updated = am.update(&state.db).await?;

    Ok(Json(serde_json::json!({
        "id": updated.id,
        "published": updated.published,
        "project_public": proj.visibility == "public",
    })))
}

// ---------- link graph ----------
#[derive(Serialize)]
struct LinkNodeDto {
    id: Uuid,
    path: String,
    title: String,
    out: usize,
    inn: usize,
    dangling: usize,
}

#[derive(Serialize)]
struct LinkEdgeDto {
    source: Uuid,
    target: Option<Uuid>,
    raw_target: String,
    #[serde(rename = "type")]
    link_type: String,
    anchor: Option<String>,
}

#[derive(Serialize)]
struct LinksDto {
    branch: BranchInfo,
    nodes: Vec<LinkNodeDto>,
    edges: Vec<LinkEdgeDto>,
}

async fn get_links(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path(slug): Path<String>,
    Query(q): Query<BranchQuery>,
) -> AppResult<Json<LinksDto>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Public).await?;
    let br = vcs::resolve_branch(&state.db, &proj, q.branch.as_deref()).await?;

    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let states = vcs::branch_doc_states(&state.db, &graph, br.head_commit_id).await?;
    let alive: Vec<Uuid> = states
        .values()
        .filter(|s| s.change_type != "deleted")
        .map(|s| s.document_id)
        .collect();

    let edges = link_edge::Entity::find()
        .filter(link_edge::Column::BranchId.eq(br.id))
        .all(&state.db)
        .await?;

    let docs = if alive.is_empty() {
        vec![]
    } else {
        document::Entity::find()
            .filter(document::Column::ProjectId.eq(proj.id))
            .filter(document::Column::Id.is_in(alive))
            .all(&state.db)
            .await?
    };

    let mut out = vec![0usize; docs.len()];
    let mut inn = vec![0usize; docs.len()];
    let mut dangling = vec![0usize; docs.len()];
    let idx: std::collections::HashMap<Uuid, usize> =
        docs.iter().enumerate().map(|(i, d)| (d.id, i)).collect();

    let edge_dtos: Vec<LinkEdgeDto> = edges
        .iter()
        .map(|e| {
            if let Some(si) = idx.get(&e.source_doc_id) {
                out[*si] += 1;
                if e.target_doc_id.is_none() {
                    dangling[*si] += 1;
                }
            }
            if let Some(&ti) = e.target_doc_id.as_ref().and_then(|t| idx.get(t)) {
                inn[ti] += 1;
            }
            LinkEdgeDto {
                source: e.source_doc_id,
                target: e.target_doc_id,
                raw_target: e.raw_target.clone(),
                link_type: e.link_type.clone(),
                anchor: e.anchor.clone(),
            }
        })
        .collect();

    let nodes: Vec<LinkNodeDto> = docs
        .iter()
        .enumerate()
        .map(|(i, d)| LinkNodeDto {
            id: d.id,
            path: d.path.clone(),
            title: d.title.clone(),
            out: out[i],
            inn: inn[i],
            dangling: dangling[i],
        })
        .collect();

    Ok(Json(LinksDto {
        branch: BranchInfo {
            id: br.id,
            name: br.name,
            is_default: br.is_default,
        },
        nodes,
        edges: edge_dtos,
    }))
}
