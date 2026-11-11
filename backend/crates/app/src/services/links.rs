//! Link tree: extract markdown links (relative md links + wiki links) with
//! comrak, resolve them against the live documents of a branch, and maintain
//! the `link_edges` table incrementally after every commit.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use comrak::{parse_document, Arena, Options};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel,
    QueryFilter, Set,
};
use uuid::Uuid;

use crate::entities::{doc_alias, document, link_edge};
use crate::services::vcs;

/// A raw link extracted from a document (target as written, before resolution).
#[derive(Debug, Clone)]
pub struct RawLink {
    /// Target as written in the document (anchor stripped).
    pub raw_target: String,
    /// md_relative | wiki
    pub link_type: &'static str,
    pub anchor: Option<String>,
    pub display_text: Option<String>,
    pub line_no: i32,
}

fn is_external(url: &str) -> bool {
    url.is_empty()
        || url.starts_with('#')
        || url.starts_with('/')
        || url.contains("://")
        || url.starts_with("mailto:")
        || url.starts_with("tel:")
        || url.starts_with("data:")
}

/// Split `path#anchor` into (path, anchor).
fn split_anchor(url: &str) -> (String, Option<String>) {
    match url.split_once('#') {
        Some((p, a)) => (p.to_string(), Some(a.to_string())),
        None => (url.to_string(), None),
    }
}

fn first_text(node: comrak::Node<'_>) -> Option<String> {
    for n in node.descendants() {
        if let comrak::nodes::NodeValue::Text(t) = &n.data.borrow().value {
            let s = t.to_string();
            if !s.trim().is_empty() {
                return Some(s.chars().take(100).collect());
            }
        }
    }
    None
}

/// Extract all internal links from markdown content.
/// Supports `[text](relative.md#anchor)` and wiki links `[[target|text]]`.
pub fn extract_links(content: &str) -> Vec<RawLink> {
    let arena = Arena::new();
    let mut options = Options::default();
    options.extension.wikilinks_title_after_pipe = true;
    let root = parse_document(&arena, content, &options);

    let mut out = Vec::new();
    // `link_edges` keeps one row per (branch, source doc, raw target, line), so
    // the same target written twice on one line (e.g. two columns of a table
    // cell pointing at the same document) must not be emitted twice.
    let mut seen: HashSet<(String, i32)> = HashSet::new();
    for node in root.descendants() {
        let data = node.data.borrow();
        let (raw_url, link_type, display) = match &data.value {
            comrak::nodes::NodeValue::Link(l) => (l.url.clone(), "md_relative", first_text(node)),
            comrak::nodes::NodeValue::WikiLink(w) => (w.url.clone(), "wiki", first_text(node)),
            _ => continue,
        };
        drop(data);

        let url = raw_url.trim();
        if is_external(url) || url.is_empty() {
            continue;
        }
        let url = url.trim_start_matches("./");
        let (target, anchor) = split_anchor(url);
        // `..` segments are fine: clean_path rejects targets that escape the
        // project root, so only genuinely unsafe paths are dropped there.
        if target.is_empty() || target.contains('\\') {
            continue;
        }
        let line_no = node.data.borrow().sourcepos.start.line as i32;
        if !seen.insert((target.clone(), line_no)) {
            continue;
        }
        out.push(RawLink {
            raw_target: target,
            link_type,
            anchor,
            display_text: display,
            line_no,
        });
    }
    out
}

/// Resolve raw link targets against the live document set of a branch.
#[derive(Debug, Clone, Default)]
pub struct PathResolver {
    by_path: HashMap<String, Uuid>,
    by_base: HashMap<String, Vec<Uuid>>,
    /// 改名 / 移动前的旧路径（只包含仍然存活的文档）
    alias_by_path: HashMap<String, Uuid>,
    alias_by_base: HashMap<String, Vec<Uuid>>,
}

fn cap(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        s
    } else {
        s.chars().take(max).collect()
    }
}

fn cap_opt(s: Option<String>, max: usize) -> Option<String> {
    s.map(|s| cap(s, max))
}

/// Normalize a `/`-joined relative path (resolve `.` and `..` segments).
pub(crate) fn clean_path(dir: &str, rel: &str) -> Option<String> {
    let rel = rel.trim().trim_start_matches("./");
    let joined: Vec<&str> = if rel.starts_with('/') || dir.is_empty() {
        // absolute target, or already at the root: use it as-is
        rel.split('/').collect()
    } else {
        let mut v: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
        v.extend(rel.split('/'));
        v
    };
    let mut stack: Vec<&str> = Vec::with_capacity(joined.len());
    for seg in joined {
        match seg {
            "" | "." => {}
            ".." => {
                // needs a segment to pop, otherwise it escapes the project root
                stack.pop()?;
            }
            s => stack.push(s),
        }
    }
    if stack.is_empty() {
        return None;
    }
    Some(stack.join("/"))
}

impl PathResolver {
    pub fn new(paths: impl Iterator<Item = (String, Uuid)>) -> Self {
        let mut r = PathResolver {
            by_path: HashMap::new(),
            by_base: HashMap::new(),
            alias_by_path: HashMap::new(),
            alias_by_base: HashMap::new(),
        };
        for (p, id) in paths {
            r.by_base
                .entry(p.rsplit('/').next().unwrap_or(&p).to_string())
                .or_default()
                .push(id);
            r.by_path.insert(p, id);
        }
        r
    }

    /// 旧路径别名：真实路径永远优先，别名只在真实路径（含文件名回退）
    /// 都失败时参与解析。
    pub fn with_aliases(mut self, aliases: impl Iterator<Item = (String, Uuid)>) -> Self {
        for (p, id) in aliases {
            self.alias_by_base
                .entry(p.rsplit('/').next().unwrap_or(&p).to_string())
                .or_default()
                .push(id);
            self.alias_by_path.insert(p, id);
        }
        self
    }

    fn lookup_path(&self, path: &str) -> Option<Uuid> {
        self.by_path
            .get(path)
            .copied()
            .or_else(|| self.alias_by_path.get(path).copied())
    }

    /// 真实文件名存在但重名时不猜；只有真实文件名完全找不到才回退到别名。
    fn lookup_base(&self, base: &str) -> Option<Uuid> {
        if let Some(ids) = self.by_base.get(base) {
            return match ids.as_slice() {
                [id] => Some(*id),
                _ => None,
            };
        }
        match self.alias_by_base.get(base).map(|v| v.as_slice()) {
            Some([id]) => Some(*id),
            _ => None,
        }
    }

    pub fn resolve(&self, source_dir: &str, raw_target: &str, link_type: &str) -> Option<Uuid> {
        match link_type {
            "wiki" => {
                // exact path, then +.md, then unique basename (Obsidian-style),
                // then the same sequence over renamed-away paths
                if let Some(id) = self.lookup_path(raw_target) {
                    return Some(id);
                }
                let with_ext = if raw_target.to_lowercase().ends_with(".md")
                    || raw_target.to_lowercase().ends_with(".markdown")
                {
                    raw_target.to_string()
                } else {
                    format!("{raw_target}.md")
                };
                if let Some(id) = self.lookup_path(&with_ext) {
                    return Some(id);
                }
                let base = with_ext.rsplit('/').next().unwrap_or(&with_ext);
                self.lookup_base(base)
            }
            _ => {
                let path = clean_path(source_dir, raw_target)?;
                if let Some(id) = self.lookup_path(&path) {
                    return Some(id);
                }
                // links commonly omit the extension
                let with_ext = if path.to_lowercase().ends_with(".md")
                    || path.to_lowercase().ends_with(".markdown")
                {
                    path
                } else {
                    format!("{path}.md")
                };
                if let Some(id) = self.lookup_path(&with_ext) {
                    return Some(id);
                }
                // 文档被移动后旧相对路径失效；项目保证文件名唯一，按文件名回退。
                // 改名过的文档靠 alias_by_base 继续命中。
                let base = with_ext.rsplit('/').next().unwrap_or(&with_ext);
                self.lookup_base(base)
            }
        }
    }
}

/// One document whose links need re-extraction after a commit
/// (`content: None` means the document was deleted on the branch).
pub struct LinkUpdate<'a> {
    pub doc_id: Uuid,
    pub path: &'a str,
    pub content: Option<&'a str>,
}

fn dir_of(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => path[..i].to_string(),
        None => String::new(),
    }
}

/// Rebuild the link edges affected by a commit. `head` is the new branch head
/// after the commit; the whole update should run inside the same transaction.
/// 记录文档的旧路径（改名 / 移动）。同一路径后来被其他文档占用时更新
/// 指向，真实路径在解析时永远优先，所以不会影响现存文档。
pub async fn record_alias<C: ConnectionTrait>(
    db: &C,
    project_id: Uuid,
    document_id: Uuid,
    path: &str,
) -> Result<(), DbErr> {
    let existing = doc_alias::Entity::find()
        .filter(doc_alias::Column::ProjectId.eq(project_id))
        .filter(doc_alias::Column::Path.eq(path))
        .one(db)
        .await?;
    match existing {
        Some(alias) if alias.document_id != document_id => {
            let mut am = alias.into_active_model();
            am.document_id = Set(document_id);
            am.update(db).await?;
        }
        Some(_) => {}
        None => {
            doc_alias::ActiveModel {
                id: Set(Uuid::now_v7()),
                project_id: Set(project_id),
                document_id: Set(document_id),
                path: Set(path.to_string()),
                created_at: Set(Utc::now()),
            }
            .insert(db)
            .await?;
        }
    }
    Ok(())
}

pub async fn after_commit(
    db: &impl ConnectionTrait,
    project_id: Uuid,
    branch_id: Uuid,
    head: Option<Uuid>,
    updates: &[LinkUpdate<'_>],
) -> Result<(), DbErr> {
    if updates.is_empty() {
        return Ok(());
    }

    // Current alive doc set of the branch (after the commit).
    let graph = vcs::CommitGraph::load(db, project_id).await?;
    let states = vcs::branch_doc_states(db, &graph, head).await?;
    let alive_ids: Vec<Uuid> = states
        .values()
        .filter(|s| s.change_type != "deleted")
        .map(|s| s.document_id)
        .collect();

    let mut path_by_id: HashMap<Uuid, String> = HashMap::new();
    if !alive_ids.is_empty() {
        let docs = document::Entity::find()
            .filter(document::Column::ProjectId.eq(project_id))
            .filter(document::Column::Id.is_in(alive_ids))
            .all(db)
            .await?;
        for d in docs {
            path_by_id.insert(d.id, d.path);
        }
    }
    let resolver = PathResolver::new(path_by_id.iter().map(|(id, p)| (p.clone(), *id))).with_aliases(
        doc_alias::Entity::find()
            .filter(doc_alias::Column::ProjectId.eq(project_id))
            .all(db)
            .await?
            .into_iter()
            // 已删除 / 不在本分支的文档不参与别名解析
            .filter(|a| path_by_id.contains_key(&a.document_id))
            .map(|a| (a.path, a.document_id)),
    );

    // 1) rebuild outgoing edges of updated docs (drop them for deletions)
    for u in updates {
        link_edge::Entity::delete_many()
            .filter(link_edge::Column::BranchId.eq(branch_id))
            .filter(link_edge::Column::SourceDocId.eq(u.doc_id))
            .exec(db)
            .await?;
        let Some(content) = u.content else { continue };
        if !path_by_id.contains_key(&u.doc_id) {
            continue; // not alive on this branch
        }
        let dir = dir_of(u.path);
        for raw in extract_links(content) {
            let target = resolver.resolve(&dir, &raw.raw_target, raw.link_type);
            link_edge::ActiveModel {
                id: Set(Uuid::now_v7()),
                project_id: Set(project_id),
                branch_id: Set(branch_id),
                source_doc_id: Set(u.doc_id),
                target_doc_id: Set(target),
                raw_target: Set(cap(raw.raw_target, 2048)),
                link_type: Set(raw.link_type.to_string()),
                anchor: Set(cap_opt(raw.anchor, 1024)),
                display_text: Set(cap_opt(raw.display_text, 1024)),
                line_no: Set(Some(raw.line_no)),
            }
            .insert(db)
            .await?;
        }
    }

    // 2) edges pointing at deleted docs become dangling
    let deleted: Vec<Uuid> = updates
        .iter()
        .filter(|u| u.content.is_none())
        .map(|u| u.doc_id)
        .collect();
    if !deleted.is_empty() {
        link_edge::Entity::update_many()
            .col_expr(
                link_edge::Column::TargetDocId,
                sea_orm::sea_query::Expr::value(Option::<Uuid>::None),
            )
            .filter(link_edge::Column::BranchId.eq(branch_id))
            .filter(link_edge::Column::TargetDocId.is_in(deleted))
            .exec(db)
            .await?;
    }

    // 3) re-resolve dangling edges (new/renamed docs may satisfy them now)
    let dangling = link_edge::Entity::find()
        .filter(link_edge::Column::BranchId.eq(branch_id))
        .filter(link_edge::Column::TargetDocId.is_null())
        .all(db)
        .await?;
    for e in dangling {
        let Some(src_path) = path_by_id.get(&e.source_doc_id) else {
            // source no longer alive: stale edge, drop it
            link_edge::Entity::delete_by_id(e.id).exec(db).await?;
            continue;
        };
        let dir = dir_of(src_path);
        let resolved = resolver.resolve(&dir, &e.raw_target, &e.link_type);
        if resolved != e.target_doc_id {
            let mut am = e.into_active_model();
            am.target_doc_id = Set(resolved);
            am.update(db).await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_link_after_target_moved_by_unique_name() {
        let moved = Uuid::now_v7();
        let other = Uuid::now_v7();
        let resolver = PathResolver::new(
            vec![
                ("docs/api/intro.md".to_string(), moved),
                ("docs/other/b.md".to_string(), other),
            ]
            .into_iter(),
        );
        // 文档从 docs/guide/intro.md 移走：旧相对路径按唯一文件名继续解析
        assert_eq!(
            resolver.resolve("docs/guide", "intro.md", "md_relative"),
            Some(moved)
        );
        assert_eq!(
            resolver.resolve("docs/guide", "../guide/intro", "md_relative"),
            Some(moved)
        );
        assert_eq!(
            resolver.resolve("docs/other", "../guide/intro.md", "md_relative"),
            Some(moved)
        );
    }

    #[test]
    fn ambiguous_file_names_do_not_fall_back() {
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        // 正常数据不会出现（项目禁止同名文件），这里保证回退不猜测
        let resolver = PathResolver::new(
            vec![("a/x.md".to_string(), a), ("b/x.md".to_string(), b)].into_iter(),
        );
        assert_eq!(resolver.resolve("c", "x.md", "md_relative"), None);
    }

    #[test]
    fn exact_path_still_wins() {
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        let resolver = PathResolver::new(
            vec![("a/x.md".to_string(), a), ("b/x.md".to_string(), b)].into_iter(),
        );
        assert_eq!(resolver.resolve("a", "x.md", "md_relative"), Some(a));
    }

    #[test]
    fn resolves_renamed_document_through_alias() {
        let doc = Uuid::now_v7();
        let other = Uuid::now_v7();
        let resolver = PathResolver::new(
            vec![
                ("docs/guide/overview.md".to_string(), doc),
                ("docs/other/b.md".to_string(), other),
            ]
            .into_iter(),
        )
        .with_aliases(vec![("docs/guide/intro.md".to_string(), doc)].into_iter());
        assert_eq!(
            resolver.resolve("docs/guide", "intro.md", "md_relative"),
            Some(doc)
        );
        assert_eq!(
            resolver.resolve("docs/other", "../guide/intro.md", "md_relative"),
            Some(doc)
        );
        assert_eq!(resolver.resolve("docs/guide", "intro", "wiki"), Some(doc));
    }

    #[test]
    fn real_path_wins_over_alias() {
        let renamed = Uuid::now_v7();
        let fresh = Uuid::now_v7();
        let resolver = PathResolver::new(
            vec![("docs/guide/intro.md".to_string(), fresh)].into_iter(),
        )
        .with_aliases(vec![("docs/guide/intro.md".to_string(), renamed)].into_iter());
        assert_eq!(
            resolver.resolve("docs/guide", "intro.md", "md_relative"),
            Some(fresh)
        );
    }
}
