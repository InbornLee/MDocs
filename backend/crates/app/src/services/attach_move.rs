//! 文档移动 / 目录改名后的附件跟随。
//!
//! 附件按「项目内相对路径」存在磁盘上，markdown 里的相对图片引用（如
//! `./images/a.png`）跟着文档目录解析。文档换目录后，把这些引用对应的
//! 文件搬到新位置，相对路径就能继续成立。
//!
//! 安全策略：
//! - 附件仍被其他文档引用时只复制、不移动，避免弄坏别的文档；
//! - 目标位置已有同名但内容不同的文件时跳过并告警，绝不覆盖；
//! - 文件操作失败只记录告警，不回滚已经提交的文档移动。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use comrak::{parse_document, Arena, Options};
use percent_encoding::percent_decode_str;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::Serialize;
use uuid::Uuid;

use crate::entities::{doc_version, document};
use crate::error::AppResult;
use crate::services::{attachment, links, vcs};
use crate::state::AppState;

#[derive(Debug, Default, Serialize)]
pub struct AssetMoveReport {
    pub moved: usize,
    pub copied: usize,
    pub skipped: usize,
    pub warnings: Vec<String>,
}

fn dir_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

/// 文档里引用的本地附件（图片、非 markdown 文件链接），保留原始相对写法。
fn asset_refs(content: &str) -> Vec<String> {
    let arena = Arena::new();
    let options = Options::default();
    let root = parse_document(&arena, content, &options);
    let mut out = Vec::new();
    for node in root.descendants() {
        let data = node.data.borrow();
        let url = match &data.value {
            comrak::nodes::NodeValue::Image(img) => img.url.clone(),
            comrak::nodes::NodeValue::Link(link) => link.url.clone(),
            _ => continue,
        };
        drop(data);

        let decoded = percent_decode_str(url.trim()).decode_utf8_lossy().to_string();
        let target = decoded
            .split('#')
            .next()
            .unwrap_or("")
            .split('?')
            .next()
            .unwrap_or("")
            .trim();
        if target.is_empty() || target.starts_with('/') || target.starts_with("//") {
            continue;
        }
        let lower = target.to_lowercase();
        if lower.starts_with("mailto:")
            || lower.starts_with("tel:")
            || lower.starts_with("data:")
            || target.contains("://")
        {
            continue;
        }
        // markdown 文档链接交给链接解析（按文件名回退），这里只搬非文档附件
        if lower.ends_with(".md") || lower.ends_with(".markdown") {
            continue;
        }
        out.push(target.to_string());
    }
    out
}

/// 一次文档移动后的附件搬运计划项。
struct Pair {
    old_rel: String,
    new_rel: String,
}

fn dedupe(pairs: Vec<Pair>) -> Vec<Pair> {
    let mut seen = HashSet::new();
    pairs
        .into_iter()
        .filter(|p| seen.insert((p.old_rel.clone(), p.new_rel.clone())))
        .collect()
}

async fn relocate(
    root: &Path,
    pair: &Pair,
    copy_only: bool,
    report: &mut AssetMoveReport,
) {
    let src = root.join(&pair.old_rel);
    let dst = root.join(&pair.new_rel);

    match tokio::fs::metadata(&src).await {
        Ok(meta) if meta.is_file() => {}
        _ => {
            report.skipped += 1;
            return;
        }
    }

    if let Ok(meta) = tokio::fs::metadata(&dst).await {
        if meta.is_file() {
            let same = match (tokio::fs::read(&src).await, tokio::fs::read(&dst).await) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };
            report.skipped += 1;
            if !same {
                report.warnings.push(format!(
                    "目标位置已有同名附件，未覆盖：{}",
                    pair.new_rel
                ));
            }
            return;
        }
    }

    if let Some(parent) = dst.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            report
                .warnings
                .push(format!("无法创建附件目录 {}: {e}", parent.display()));
            return;
        }
    }

    if copy_only {
        match tokio::fs::copy(&src, &dst).await {
            Ok(_) => report.copied += 1,
            Err(e) => report
                .warnings
                .push(format!("复制附件失败 {}: {e}", pair.old_rel)),
        }
        return;
    }

    match tokio::fs::rename(&src, &dst).await {
        Ok(_) => report.moved += 1,
        Err(_) => {
            // rename 在跨设备时可能失败，退回复制 + 删除
            match tokio::fs::copy(&src, &dst).await {
                Ok(_) => {
                    let _ = tokio::fs::remove_file(&src).await;
                    report.moved += 1;
                }
                Err(e) => report
                    .warnings
                    .push(format!("移动附件失败 {}: {e}", pair.old_rel)),
            }
        }
    }
}

/// 在文档移动（含目录改名）提交后调用：把被移动文档引用的本地附件搬到
/// 新位置。`moved` 是 `(document_id, old_path, new_path)`。
pub async fn after_docs_moved(
    state: &AppState,
    project_id: Uuid,
    head: Option<Uuid>,
    moved: &[(Uuid, String, String)],
) -> AppResult<AssetMoveReport> {
    if moved.is_empty() {
        return Ok(AssetMoveReport::default());
    }

    // 当前分支的存活文档 + 版本内容（用于解析引用和共享判断）
    let graph = vcs::CommitGraph::load(&state.db, project_id).await?;
    let states = vcs::branch_doc_states(&state.db, &graph, head).await?;
    let alive: Vec<(Uuid, Uuid)> = states
        .values()
        .filter(|s| s.change_type != "deleted")
        .filter_map(|s| s.version_id.map(|v| (s.document_id, v)))
        .collect();
    if alive.is_empty() {
        return Ok(AssetMoveReport::default());
    }

    let doc_ids: Vec<Uuid> = alive.iter().map(|(id, _)| *id).collect();
    let docs = document::Entity::find()
        .filter(document::Column::ProjectId.eq(project_id))
        .filter(document::Column::Id.is_in(doc_ids))
        .all(&state.db)
        .await?;
    let path_by_id: HashMap<Uuid, String> = docs.iter().map(|d| (d.id, d.path.clone())).collect();

    let ver_ids: Vec<Uuid> = alive.iter().map(|(_, v)| *v).collect();
    let content_by_version: HashMap<Uuid, String> = doc_version::Entity::find()
        .filter(doc_version::Column::Id.is_in(ver_ids))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|v| (v.id, v.content))
        .collect();
    let content_by_doc: HashMap<Uuid, &String> = alive
        .iter()
        .filter_map(|(id, vid)| content_by_version.get(vid).map(|c| (*id, c)))
        .collect();

    // 1) 本次移动的文档 → (old_rel, new_rel)
    let moved_ids: HashSet<Uuid> = moved.iter().map(|(id, _, _)| *id).collect();
    let mut pairs: Vec<Pair> = Vec::new();
    for (id, old_path, new_path) in moved {
        let Some(content) = content_by_doc.get(id) else {
            continue;
        };
        let old_dir = dir_of(old_path);
        let new_dir = dir_of(new_path);
        for src in asset_refs(content) {
            let Some(old_rel) = links::clean_path(old_dir, &src) else {
                continue;
            };
            let Some(new_rel) = links::clean_path(new_dir, &src) else {
                continue;
            };
            if old_rel == new_rel {
                continue;
            }
            if attachment::validate_asset_path(&old_rel).is_err()
                || attachment::validate_asset_path(&new_rel).is_err()
            {
                continue;
            }
            pairs.push(Pair { old_rel, new_rel });
        }
    }
    let pairs = dedupe(pairs);
    if pairs.is_empty() {
        return Ok(AssetMoveReport::default());
    }
    let old_targets: HashSet<&str> = pairs.iter().map(|p| p.old_rel.as_str()).collect();

    // 2) 未被移动的文档是否也引用了这些附件（是则只能复制）
    let mut shared: HashSet<String> = HashSet::new();
    for (id, content) in &content_by_doc {
        if moved_ids.contains(id) {
            continue;
        }
        let Some(path) = path_by_id.get(id) else {
            continue;
        };
        let dir = dir_of(path);
        for src in asset_refs(content) {
            if let Some(rel) = links::clean_path(dir, &src) {
                if old_targets.contains(rel.as_str()) {
                    shared.insert(rel);
                }
            }
        }
    }

    // 3) 同一旧文件可能对应多个新位置：只有「独占且唯一目标」才直接移动
    let mut by_old: HashMap<String, Vec<String>> = HashMap::new();
    for p in &pairs {
        by_old
            .entry(p.old_rel.clone())
            .or_default()
            .push(p.new_rel.clone());
    }

    let root = attachment::project_dir(state, project_id);
    let mut report = AssetMoveReport::default();
    for (old_rel, mut new_rels) in by_old {
        new_rels.sort();
        new_rels.dedup();
        let copy_only = shared.contains(&old_rel) || new_rels.len() > 1;
        for new_rel in new_rels {
            let pair = Pair {
                old_rel: old_rel.clone(),
                new_rel,
            };
            relocate(&root, &pair, copy_only, &mut report).await;
        }
    }
    Ok(report)
}
