//! 文档写操作（新建 / 编辑 / 移动 / 删除 / 回滚）的核心逻辑。
//!
//! 抽出来是为了让 REST 路由（`routes/document.rs`）和 MCP 写工具（`mcp.rs`）
//! 共用同一套版本化语义：每次写入都会生成 `doc_version` + `commit`，
//! 因此任何编辑都能在历史里查到并回滚。

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, QueryFilter, Set,
    TransactionTrait,
};
use uuid::Uuid;

use crate::entities::{branch, commit_doc, doc_version, document, project};
use crate::error::{AppError, AppResult};
use crate::services::{attach_move, attach_move::AssetMoveReport, links, links::LinkUpdate, vcs};
use crate::state::AppState;

/// 写入操作的统一结果。
pub struct WriteOutcome {
    /// 新建 / 编辑 / 回滚产生的新版本；`unchanged` 时为当前 head 版本
    pub version_id: Option<Uuid>,
    /// 新建 / 编辑 / 回滚产生的提交；`unchanged` 时为当前 head 提交
    pub commit_id: Option<Uuid>,
    /// 文档最后更新时间（`unchanged` 时为当前状态的时间）
    pub updated_at: Option<DateTime<Utc>>,
    /// 内容与当前 head 相同，没有产生新提交
    pub unchanged: bool,
}

/// 新建文档的结果。
pub struct CreateOutcome {
    pub doc_id: Uuid,
    pub path: String,
    pub title: String,
    pub version_id: Uuid,
    pub commit_id: Uuid,
}

/// 移动 / 改名结果。
pub struct MoveOutcome {
    pub path: String,
    pub commit_id: Option<Uuid>,
    pub unchanged: bool,
    /// 跟着文档一起移动的附件报告
    pub assets: AssetMoveReport,
}

/// 删除结果。
pub struct DeleteOutcome {
    pub path: String,
    pub commit_id: Uuid,
}

pub fn short_id(id: Option<Uuid>) -> String {
    match id {
        Some(u) => u.to_string().chars().take(8).collect(),
        None => "current".to_string(),
    }
}

/// 提交信息：空白（或未传）时用默认值
fn msg_or<'a>(message: Option<&'a str>, default: &'a str) -> &'a str {
    message
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(default)
}

pub async fn load_doc(
    db: &impl ConnectionTrait,
    proj: &project::Model,
    doc_id: Uuid,
) -> AppResult<document::Model> {
    document::Entity::find_by_id(doc_id)
        .one(db)
        .await?
        .filter(|d| d.project_id == proj.id)
        .ok_or_else(|| AppError::NotFound("document not found".into()))
}

/// 拒绝与当前分支上存活文档冲突的路径：完全同名，或文件名与别处重复。
/// `exclude` 跳过正在被改名的文档自身。
pub async fn check_path_free(
    db: &impl ConnectionTrait,
    proj: &project::Model,
    states: &HashMap<Uuid, vcs::DocState>,
    path: &str,
    exclude: Option<Uuid>,
) -> AppResult<()> {
    let alive: Vec<Uuid> = states
        .values()
        .filter(|s| s.change_type != "deleted")
        .map(|s| s.document_id)
        .filter(|id| Some(*id) != exclude)
        .collect();
    if alive.is_empty() {
        return Ok(());
    }
    let docs = document::Entity::find()
        .filter(document::Column::ProjectId.eq(proj.id))
        .filter(document::Column::Id.is_in(alive))
        .all(db)
        .await?;
    if docs.iter().any(|d| d.path == path) {
        return Err(AppError::Conflict(format!(
            "a document already exists at this path: {path}"
        )));
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if let Some(same) = docs
        .iter()
        .find(|d| d.path.rsplit('/').next().unwrap_or(d.path.as_str()) == name)
    {
        return Err(AppError::Conflict(format!(
            "another document with the same file name exists in this project: {}",
            same.path
        )));
    }
    Ok(())
}

/// 新建文档：占用路径（或复用已删除文档的旧行）并写入第一个版本。
pub async fn create(
    state: &AppState,
    proj: &project::Model,
    br: &branch::Model,
    raw_path: &str,
    content: &str,
    user_id: Uuid,
    message: Option<&str>,
) -> AppResult<CreateOutcome> {
    let path = raw_path.trim().trim_start_matches("./").to_string();
    vcs::validate_doc_path(&path)?;

    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let states = vcs::branch_doc_states(&state.db, &graph, br.head_commit_id).await?;
    check_path_free(&state.db, proj, &states, &path, None).await?;

    let now = Utc::now();
    let title = vcs::extract_title(content, &path);
    let txn = state.db.begin().await?;

    // 路径曾被删除过：复用同一行 documents，保留 id 与历史版本链
    let doc = match document::Entity::find()
        .filter(document::Column::ProjectId.eq(proj.id))
        .filter(document::Column::Path.eq(&path))
        .one(&txn)
        .await?
    {
        Some(existing) => {
            let mut am = existing.into_active_model();
            am.title = Set(title.clone());
            am.updated_at = Set(now);
            am.update(&txn).await?
        }
        None => {
            document::ActiveModel {
                id: Set(Uuid::now_v7()),
                project_id: Set(proj.id),
                path: Set(path.clone()),
                title: Set(title.clone()),
                published: Set(true),
                created_at: Set(now),
                updated_at: Set(now),
            }
            .insert(&txn)
            .await?
        }
    };

    let ver = vcs::create_version(&txn, doc.id, content, user_id).await?;
    let default_msg = format!("create {path}");
    let commit = vcs::create_commit(
        &txn,
        proj.id,
        br.id,
        br.head_commit_id,
        user_id,
        msg_or(message, &default_msg),
        "edit",
        vec![vcs::Change {
            document_id: doc.id,
            change_type: "added",
            version_id: Some(ver.id),
            old_path: None,
        }],
    )
    .await?;
    links::after_commit(
        &txn,
        proj.id,
        br.id,
        Some(commit.id),
        &[LinkUpdate {
            doc_id: doc.id,
            path: &path,
            content: Some(content),
        }],
    )
    .await?;
    txn.commit().await?;

    Ok(CreateOutcome {
        doc_id: doc.id,
        path,
        title,
        version_id: ver.id,
        commit_id: commit.id,
    })
}

/// 保存文档正文：产生新版本 + 提交；内容未变时不产生提交。
#[allow(clippy::too_many_arguments)]
pub async fn save(
    state: &AppState,
    proj: &project::Model,
    br: &branch::Model,
    doc_id: Uuid,
    user_id: Uuid,
    content: &str,
    message: Option<&str>,
    base_version_id: Option<Uuid>,
) -> AppResult<WriteOutcome> {
    let doc = load_doc(&state.db, proj, doc_id).await?;

    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let st = vcs::doc_state(&state.db, &graph, br.head_commit_id, doc_id)
        .await?
        .filter(|s| s.change_type != "deleted")
        .ok_or_else(|| AppError::NotFound("document not on this branch".into()))?;

    // 乐观锁：客户端必须基于当前版本编辑
    if let Some(base) = base_version_id {
        if st.version_id != Some(base) {
            return Err(AppError::Conflict(
                "document changed by someone else, reload and retry".into(),
            ));
        }
    }

    let Some(cur_vid) = st.version_id else {
        return Err(AppError::NotFound("document has no content".into()));
    };
    let cur_ver = doc_version::Entity::find_by_id(cur_vid)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::Internal("version missing".into()))?;
    if cur_ver.content_hash == vcs::sha256_hex(content) {
        return Ok(WriteOutcome {
            version_id: st.version_id,
            commit_id: Some(st.commit_id),
            updated_at: Some(st.updated_at),
            unchanged: true,
        });
    }

    let now = Utc::now();
    let doc_path = doc.path.clone();
    let title = vcs::extract_title(content, &doc.path);
    let txn = state.db.begin().await?;
    let ver = vcs::create_version(&txn, doc.id, content, user_id).await?;
    let default_msg = format!("edit {}", doc.path);
    let commit = vcs::create_commit(
        &txn,
        proj.id,
        br.id,
        br.head_commit_id,
        user_id,
        msg_or(message, &default_msg),
        "edit",
        vec![vcs::Change {
            document_id: doc.id,
            change_type: "modified",
            version_id: Some(ver.id),
            old_path: None,
        }],
    )
    .await?;

    let mut am: document::ActiveModel = doc.into_active_model();
    am.title = Set(title);
    am.updated_at = Set(now);
    am.update(&txn).await?;

    links::after_commit(
        &txn,
        proj.id,
        br.id,
        Some(commit.id),
        &[LinkUpdate {
            doc_id,
            path: &doc_path,
            content: Some(content),
        }],
    )
    .await?;

    txn.commit().await?;
    Ok(WriteOutcome {
        version_id: Some(ver.id),
        commit_id: Some(commit.id),
        updated_at: Some(now),
        unchanged: false,
    })
}

/// 移动 / 改名文档：写 renamed 提交，旧路径记入别名。
pub async fn move_doc(
    state: &AppState,
    proj: &project::Model,
    br: &branch::Model,
    doc_id: Uuid,
    raw_new_path: &str,
    user_id: Uuid,
    message: Option<&str>,
) -> AppResult<MoveOutcome> {
    let new_path = raw_new_path.trim().trim_start_matches("./").to_string();
    vcs::validate_doc_path(&new_path)?;
    let doc = load_doc(&state.db, proj, doc_id).await?;

    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let states = vcs::branch_doc_states(&state.db, &graph, br.head_commit_id).await?;
    let st = states
        .get(&doc_id)
        .filter(|s| s.change_type != "deleted")
        .ok_or_else(|| AppError::NotFound("document not on this branch".into()))?;
    if doc.path == new_path {
        return Ok(MoveOutcome {
            path: new_path,
            commit_id: None,
            unchanged: true,
            assets: Default::default(),
        });
    }
    check_path_free(&state.db, proj, &states, &new_path, Some(doc_id)).await?;

    let old_path = doc.path.clone();
    let now = Utc::now();
    let txn = state.db.begin().await?;
    let default_msg = format!("move {old_path} -> {new_path}");
    let commit = vcs::create_commit(
        &txn,
        proj.id,
        br.id,
        br.head_commit_id,
        user_id,
        msg_or(message, &default_msg),
        "edit",
        vec![vcs::Change {
            document_id: doc.id,
            change_type: "renamed",
            version_id: st.version_id,
            old_path: Some(old_path.clone()),
        }],
    )
    .await?;

    let mut am: document::ActiveModel = doc.into_active_model();
    am.path = Set(new_path.clone());
    am.updated_at = Set(now);
    am.update(&txn).await?;
    // 旧路径保留为别名：旧链接 / 旧书签仍能解析到这篇文档
    links::record_alias(&txn, proj.id, doc_id, &old_path).await?;

    // 相对链接按新位置重新解析
    let content = match st.version_id {
        Some(vid) => doc_version::Entity::find_by_id(vid)
            .one(&txn)
            .await?
            .map(|v| v.content),
        None => None,
    };
    links::after_commit(
        &txn,
        proj.id,
        br.id,
        Some(commit.id),
        &[LinkUpdate {
            doc_id,
            path: &new_path,
            content: content.as_deref(),
        }],
    )
    .await?;

    txn.commit().await?;

    // 文档里的相对图片跟着文档目录走；失败不回滚已提交的移动，只告警。
    let assets = attach_move::after_docs_moved(
        state,
        proj.id,
        Some(commit.id),
        &[(doc_id, old_path.clone(), new_path.clone())],
    )
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(error = %e, "move attachments after document move failed");
        Default::default()
    });

    Ok(MoveOutcome {
        path: new_path,
        commit_id: Some(commit.id),
        unchanged: false,
        assets,
    })
}

/// 删除文档：写 deleted 提交（历史仍在，可回滚恢复）。
pub async fn delete(
    state: &AppState,
    proj: &project::Model,
    br: &branch::Model,
    doc_id: Uuid,
    user_id: Uuid,
    message: Option<&str>,
) -> AppResult<DeleteOutcome> {
    let doc = load_doc(&state.db, proj, doc_id).await?;

    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let alive = vcs::doc_state(&state.db, &graph, br.head_commit_id, doc_id)
        .await?
        .is_some_and(|s| s.change_type != "deleted");
    if !alive {
        return Err(AppError::NotFound("document not on this branch".into()));
    }
    let path = doc.path.clone();
    let txn = state.db.begin().await?;
    let default_msg = format!("delete {path}");
    let commit = vcs::create_commit(
        &txn,
        proj.id,
        br.id,
        br.head_commit_id,
        user_id,
        msg_or(message, &default_msg),
        "edit",
        vec![vcs::Change {
            document_id: doc.id,
            change_type: "deleted",
            version_id: None,
            old_path: Some(path.clone()),
        }],
    )
    .await?;
    links::after_commit(
        &txn,
        proj.id,
        br.id,
        Some(commit.id),
        &[LinkUpdate {
            doc_id,
            path: &path,
            content: None,
        }],
    )
    .await?;
    txn.commit().await?;
    Ok(DeleteOutcome {
        path,
        commit_id: commit.id,
    })
}

/// 某个提交里这篇文档的正文（删除提交返回 None）。
pub async fn content_at_commit(
    db: &impl ConnectionTrait,
    doc_id: Uuid,
    commit_id: Uuid,
) -> AppResult<Option<String>> {
    let cd = commit_doc::Entity::find()
        .filter(commit_doc::Column::DocumentId.eq(doc_id))
        .filter(commit_doc::Column::CommitId.eq(commit_id))
        .one(db)
        .await?;
    let Some(cd) = cd else { return Ok(None) };
    let Some(vid) = cd.version_id else {
        return Ok(None);
    };
    Ok(doc_version::Entity::find_by_id(vid)
        .one(db)
        .await?
        .map(|v| v.content))
}

/// 某个历史版本的正文（版本必须属于这篇文档）。
pub async fn content_at_version(
    db: &impl ConnectionTrait,
    doc_id: Uuid,
    version_id: Uuid,
) -> AppResult<Option<String>> {
    Ok(doc_version::Entity::find_by_id(version_id)
        .one(db)
        .await?
        .filter(|v| v.document_id == doc_id)
        .map(|v| v.content))
}

/// 把文档回滚到 `restored` 正文：生成新的 revert 提交，不破坏中间历史。
#[allow(clippy::too_many_arguments)]
pub async fn revert(
    state: &AppState,
    proj: &project::Model,
    br: &branch::Model,
    doc_id: Uuid,
    user_id: Uuid,
    restored: &str,
    source: Option<Uuid>,
    message: Option<&str>,
) -> AppResult<WriteOutcome> {
    let doc = load_doc(&state.db, proj, doc_id).await?;

    let graph = vcs::CommitGraph::load(&state.db, proj.id).await?;
    let st = vcs::doc_state(&state.db, &graph, br.head_commit_id, doc_id).await?;
    let alive = st.as_ref().is_some_and(|s| s.change_type != "deleted");

    // 目标版本与当前分支状态一致时不做无意义的提交
    if let Some(cur_vid) = st.as_ref().and_then(|s| s.version_id) {
        if let Some(cur_ver) = doc_version::Entity::find_by_id(cur_vid)
            .one(&state.db)
            .await?
        {
            if cur_ver.content_hash == vcs::sha256_hex(restored) {
                return Ok(WriteOutcome {
                    version_id: Some(cur_vid),
                    commit_id: st.as_ref().map(|s| s.commit_id),
                    updated_at: st.as_ref().map(|s| s.updated_at),
                    unchanged: true,
                });
            }
        }
    }

    let path = doc.path.clone();
    let title = vcs::extract_title(restored, &path);
    let now = Utc::now();
    let txn = state.db.begin().await?;
    let ver = vcs::create_version(&txn, doc_id, restored, user_id).await?;
    let default_msg = format!("revert {path} to {}", short_id(source));
    let commit = vcs::create_commit(
        &txn,
        proj.id,
        br.id,
        br.head_commit_id,
        user_id,
        msg_or(message, &default_msg),
        "revert",
        vec![vcs::Change {
            document_id: doc_id,
            change_type: if alive { "modified" } else { "added" },
            version_id: Some(ver.id),
            old_path: None,
        }],
    )
    .await?;

    let mut am: document::ActiveModel = doc.into_active_model();
    am.title = Set(title);
    am.updated_at = Set(now);
    am.update(&txn).await?;

    links::after_commit(
        &txn,
        proj.id,
        br.id,
        Some(commit.id),
        &[LinkUpdate {
            doc_id,
            path: &path,
            content: Some(restored),
        }],
    )
    .await?;
    txn.commit().await?;

    Ok(WriteOutcome {
        version_id: Some(ver.id),
        commit_id: Some(commit.id),
        updated_at: Some(now),
        unchanged: false,
    })
}
