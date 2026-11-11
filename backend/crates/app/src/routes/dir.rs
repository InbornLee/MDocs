//! 显式目录（空目录 / 用户手动新建的目录）。
//!
//! 文档树里的目录原本完全由文档路径推导，因此空目录无法保留。本模块提供
//! 一层轻量的目录记录：新建时把路径上的每一级都登记下来，重命名 / 删除时
//! 连带处理其下的文档——文档的移动与删除仍然走 VCS，一个操作只产生一个
//! commit。
//!
//! 目录记录是项目级的（与 `documents.path` 一样），有文档的目录即使没有
//! 记录也能从路径推导出来，记录只负责「空目录」和显式创建这一层语义。

use axum::{
    extract::{Path, Query, State},
    routing::get,
    Extension, Json, Router,
};
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, QueryFilter, Set,
    TransactionTrait,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use uuid::Uuid;

use crate::entities::{doc_version, document, project_dir};
use crate::error::{AppError, AppResult};
use crate::services::{
    attach_move, auth::CurrentUser, links, links::LinkUpdate, perm, perm::Role, vcs,
};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/projects/{slug}/dirs",
        get(list_dirs)
            .post(create_dir)
            .patch(rename_dir)
            .delete(delete_dir),
    )
}

#[derive(Deserialize)]
struct CreateDirReq {
    path: String,
}

#[derive(Deserialize)]
struct RenameDirReq {
    path: String,
    new_path: String,
    branch: Option<String>,
}

#[derive(Deserialize)]
struct DeleteDirQuery {
    path: String,
    branch: Option<String>,
}

fn normalize(path: &str) -> String {
    path.trim().trim_start_matches("./").trim_end_matches('/').to_string()
}

/// 目录路径的校验：和文档路径同一套段规则，但必须以非 `.md` 的名字结尾。
pub fn validate_dir_path(path: &str) -> AppResult<()> {
    let bad = |r: &str| Err(AppError::BadRequest(format!("invalid directory path: {r}")));
    if path.is_empty() || path.len() > 512 {
        return bad("length must be 1-512");
    }
    if path.starts_with('/') || path.ends_with('/') || path.contains('\\') {
        return bad("must be relative with forward slashes and no trailing slash");
    }
    if path.contains("..") || path.contains("//") || path.contains('\0') || path.contains(':') {
        return bad("traversal / drive letters not allowed");
    }
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." {
            return bad("empty segment");
        }
    }
    let lower = path.to_lowercase();
    if lower.ends_with(".md") || lower.ends_with(".markdown") {
        return bad("a directory cannot use a markdown file name");
    }
    Ok(())
}

/// `docs/arch/db` → `["docs", "docs/arch", "docs/arch/db"]`
fn with_parents(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for seg in path.split('/') {
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(seg);
        out.push(cur.clone());
    }
    out
}

/// All explicit directory records under (and including) `path`.
async fn dirs_under<C: ConnectionTrait>(
    db: &C,
    project_id: Uuid,
    path: &str,
) -> Result<Vec<project_dir::Model>, sea_orm::DbErr> {
    project_dir::Entity::find()
        .filter(project_dir::Column::ProjectId.eq(project_id))
        .filter(
            sea_orm::Condition::any()
                .add(project_dir::Column::Path.eq(path))
                .add(project_dir::Column::Path.starts_with(format!("{path}/"))),
        )
        .all(db)
        .await
}

async fn list_dirs(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path(slug): Path<String>,
) -> AppResult<Json<Vec<String>>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Public).await?;
    let mut paths: Vec<String> = project_dir::Entity::find()
        .filter(project_dir::Column::ProjectId.eq(proj.id))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|d| d.path)
        .collect();
    paths.sort();
    Ok(Json(paths))
}

async fn create_dir(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path(slug): Path<String>,
    Json(req): Json<CreateDirReq>,
) -> AppResult<Json<Value>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Editor).await?;
    let path = normalize(&req.path);
    validate_dir_path(&path)?;

    let now = Utc::now();
    let txn = state.db.begin().await?;
    // 只插入缺失的层级（已存在的目录可能是从文档路径推导出来的，
    // 也可能是之前显式创建过）
    let existing: std::collections::HashSet<String> = project_dir::Entity::find()
        .filter(project_dir::Column::ProjectId.eq(proj.id))
        .all(&txn)
        .await?
        .into_iter()
        .map(|d| d.path)
        .collect();
    for p in with_parents(&path) {
        if existing.contains(&p) {
            continue;
        }
        project_dir::Entity::insert(project_dir::ActiveModel {
            id: Set(Uuid::now_v7()),
            project_id: Set(proj.id),
            path: Set(p),
            created_at: Set(now),
        })
        .exec(&txn)
        .await?;
    }
    txn.commit().await?;

    Ok(Json(json!({ "path": path })))
}

async fn rename_dir(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path(slug): Path<String>,
    Json(req): Json<RenameDirReq>,
) -> AppResult<Json<Value>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Editor).await?;

    let old_path = normalize(&req.path);
    let new_path = normalize(&req.new_path);
    validate_dir_path(&old_path)?;
    validate_dir_path(&new_path)?;
    if old_path == new_path {
        return Ok(Json(json!({ "path": new_path, "moved": 0, "unchanged": true })));
    }
    if new_path.starts_with(&format!("{old_path}/")) {
        return Err(AppError::BadRequest(
            "cannot move a directory into itself".into(),
        ));
    }

    let br = vcs::resolve_branch(&state.db, &proj, req.branch.as_deref()).await?;
    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let states = vcs::branch_doc_states(&state.db, &graph, br.head_commit_id).await?;

    let alive_ids: Vec<Uuid> = states
        .values()
        .filter(|s| s.change_type != "deleted")
        .map(|s| s.document_id)
        .collect();
    let alive = if alive_ids.is_empty() {
        vec![]
    } else {
        document::Entity::find()
            .filter(document::Column::ProjectId.eq(proj.id))
            .filter(document::Column::Id.is_in(alive_ids))
            .all(&state.db)
            .await?
    };

    // 目录本身可以只存在于记录里（空目录），也可以只由文档推导出来，
    // 所以两种来源都算「这个目录存在」。
    let old_dirs = dirs_under(&state.db, proj.id, &old_path).await?;
    let prefix = format!("{old_path}/");
    let moving: Vec<(document::Model, String)> = alive
        .iter()
        .filter(|d| d.path.starts_with(&prefix))
        .map(|d| {
            let target = format!("{new_path}/{}", &d.path[prefix.len()..]);
            (d.clone(), target)
        })
        .collect();
    if old_dirs.is_empty() && moving.is_empty() {
        return Err(AppError::NotFound("directory not found".into()));
    }

    // 目标目录里不能已经有同名文档：项目内文件名必须唯一。
    let moving_ids: Vec<Uuid> = moving.iter().map(|(d, _)| d.id).collect();
    let others: Vec<&document::Model> = alive
        .iter()
        .filter(|d| !moving_ids.contains(&d.id))
        .collect();
    for (_, target) in &moving {
        let name = target.rsplit('/').next().unwrap_or(target);
        if let Some(o) = others.iter().find(|o| {
            o.path == *target || o.path.rsplit('/').next().unwrap_or(&o.path) == name
        }) {
            return Err(AppError::Conflict(format!(
                "目标目录里已存在同名文档：{}",
                o.path
            )));
        }
    }

    // 目录记录也要避开目标位置已有的记录。
    let old_dir_paths: Vec<&str> = old_dirs.iter().map(|d| d.path.as_str()).collect();
    let target_dirs = dirs_under(&state.db, proj.id, &new_path).await?;
    if let Some(d) = target_dirs
        .iter()
        .find(|d| !old_dir_paths.contains(&d.path.as_str()))
    {
        return Err(AppError::Conflict(format!(
            "目标目录已存在：{}",
            d.path
        )));
    }

    let now = Utc::now();
    let txn = state.db.begin().await?;

    let mut commit_id = None;
    if !moving.is_empty() {
        let changes: Vec<vcs::Change> = moving
            .iter()
            .map(|(doc, _target)| vcs::Change {
                document_id: doc.id,
                change_type: "renamed",
                version_id: states.get(&doc.id).and_then(|s| s.version_id),
                old_path: Some(doc.path.clone()),
            })
            .collect();
        let commit = vcs::create_commit(
            &txn,
            proj.id,
            br.id,
            br.head_commit_id,
            cur.id,
            &format!("rename directory {old_path} -> {new_path}"),
            "edit",
            changes,
        )
        .await?;

        // 版本内容用于重算被移动文档的出链（相对路径的基准目录变了）
        let ver_ids: Vec<Uuid> = moving
            .iter()
            .filter_map(|(doc, _)| states.get(&doc.id).and_then(|s| s.version_id))
            .collect();
        let contents: HashMap<Uuid, String> = if ver_ids.is_empty() {
            HashMap::new()
        } else {
            doc_version::Entity::find()
                .filter(doc_version::Column::Id.is_in(ver_ids))
                .all(&txn)
                .await?
                .into_iter()
                .map(|v| (v.id, v.content))
                .collect()
        };

        for (doc, target) in &moving {
            let mut am: document::ActiveModel = doc.clone().into_active_model();
            am.path = Set(target.clone());
            am.updated_at = Set(now);
            am.update(&txn).await?;
            links::record_alias(&txn, proj.id, doc.id, &doc.path).await?;
        }

        let updates: Vec<LinkUpdate> = moving
            .iter()
            .map(|(doc, target)| {
                let content = states
                    .get(&doc.id)
                    .and_then(|s| s.version_id)
                    .and_then(|vid| contents.get(&vid))
                    .map(|s| s.as_str());
                LinkUpdate {
                    doc_id: doc.id,
                    path: target,
                    content,
                }
            })
            .collect();
        links::after_commit(&txn, proj.id, br.id, Some(commit.id), &updates).await?;
        commit_id = Some(commit.id);
    }

    if !old_dirs.is_empty() {
        project_dir::Entity::delete_many()
            .filter(project_dir::Column::ProjectId.eq(proj.id))
            .filter(
                sea_orm::Condition::any()
                    .add(project_dir::Column::Path.eq(&old_path))
                    .add(project_dir::Column::Path.starts_with(format!("{old_path}/"))),
            )
            .exec(&txn)
            .await?;
        for d in &old_dirs {
            let suffix = &d.path[old_path.len()..];
            project_dir::Entity::insert(project_dir::ActiveModel {
                id: Set(Uuid::now_v7()),
                project_id: Set(proj.id),
                path: Set(format!("{new_path}{suffix}")),
                created_at: Set(d.created_at),
            })
            .exec(&txn)
            .await?;
        }
    }

    txn.commit().await?;

    // 目录下的文档换目录后，其相对图片引用跟着搬（共享附件只复制）。
    let moved_pairs: Vec<(Uuid, String, String)> = moving
        .iter()
        .map(|(doc, target)| (doc.id, doc.path.clone(), target.clone()))
        .collect();
    let assets = attach_move::after_docs_moved(&state, proj.id, commit_id, &moved_pairs)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "move attachments after directory rename failed");
            Default::default()
        });

    Ok(Json(json!({
        "path": new_path,
        "moved": moving.len(),
        "commit_id": commit_id,
        "assets": assets,
    })))
}

async fn delete_dir(
    State(state): State<AppState>,
    Extension(cur): Extension<CurrentUser>,
    Path(slug): Path<String>,
    Query(req): Query<DeleteDirQuery>,
) -> AppResult<Json<Value>> {
    let proj = perm::get_project(&state.db, &slug).await?;
    perm::require_role(&state.db, &proj, cur.id, Role::Editor).await?;

    let path = normalize(&req.path);
    validate_dir_path(&path)?;
    let br = vcs::resolve_branch(&state.db, &proj, req.branch.as_deref()).await?;
    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let states = vcs::branch_doc_states(&state.db, &graph, br.head_commit_id).await?;

    let alive_ids: Vec<Uuid> = states
        .values()
        .filter(|s| s.change_type != "deleted")
        .map(|s| s.document_id)
        .collect();
    let alive = if alive_ids.is_empty() {
        vec![]
    } else {
        document::Entity::find()
            .filter(document::Column::ProjectId.eq(proj.id))
            .filter(document::Column::Id.is_in(alive_ids))
            .all(&state.db)
            .await?
    };
    let prefix = format!("{path}/");
    let doomed: Vec<document::Model> = alive
        .into_iter()
        .filter(|d| d.path.starts_with(&prefix))
        .collect();

    let records = dirs_under(&state.db, proj.id, &path).await?;
    if doomed.is_empty() && records.is_empty() {
        return Err(AppError::NotFound("directory not found".into()));
    }

    let txn = state.db.begin().await?;
    let mut commit_id = None;
    if !doomed.is_empty() {
        let changes: Vec<vcs::Change> = doomed
            .iter()
            .map(|d| vcs::Change {
                document_id: d.id,
                change_type: "deleted",
                version_id: None,
                old_path: Some(d.path.clone()),
            })
            .collect();
        let commit = vcs::create_commit(
            &txn,
            proj.id,
            br.id,
            br.head_commit_id,
            cur.id,
            &format!("delete directory {path}"),
            "edit",
            changes,
        )
        .await?;
        let updates: Vec<LinkUpdate> = doomed
            .iter()
            .map(|d| LinkUpdate {
                doc_id: d.id,
                path: &d.path,
                content: None,
            })
            .collect();
        links::after_commit(&txn, proj.id, br.id, Some(commit.id), &updates).await?;
        commit_id = Some(commit.id);
    }

    project_dir::Entity::delete_many()
        .filter(project_dir::Column::ProjectId.eq(proj.id))
        .filter(
            sea_orm::Condition::any()
                .add(project_dir::Column::Path.eq(&path))
                .add(project_dir::Column::Path.starts_with(format!("{path}/"))),
        )
        .exec(&txn)
        .await?;

    txn.commit().await?;

    Ok(Json(json!({
        "path": path,
        "deleted": doomed.len(),
        "commit_id": commit_id,
    })))
}
