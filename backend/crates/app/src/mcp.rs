//! MCP server exposing documentation as an AI knowledge base.
//!
//! Served over the Streamable HTTP transport at `/mcp`. Read tools follow the same
//! visibility rules as the public site: only projects with `visibility =
//! "public"` and documents with `published = true` are visible to anonymous
//! callers. A valid `Authorization: Bearer mdocs_...` token widens the scope to
//! every project the token owner is a member of, including unpublished drafts.
//! Write tools (`save_document` / `create_document` / `move_document` /
//! `delete_document` / `revert_document`) additionally require a token with
//! `scope=write` and the Editor role, and every write creates a version +
//! commit so it stays visible in history and can be reverted.
//!
//! Besides tools, the server exposes MCP resources (`mdocs://{project}/{path}`)
//! so clients can pull documents directly, and a citation-oriented prompt.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::{extract::ConnectInfo, http::request::Parts};
use rmcp::{
    handler::server::{
        tool::{Extension, ToolCallContext, ToolRouter},
        wrapper::Parameters,
    },
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        GetPromptRequestParams, GetPromptResponse, ListPromptsResult, ListResourceTemplatesResult,
        ListResourcesResult, PaginatedRequestParams, Prompt, PromptArgument, PromptMessage,
        ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
        ResourceContents, ResourceTemplate, Role,
    },
    service::RequestContext,
    tool, tool_handler, tool_router, ErrorData as McpError, RoleServer,
};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::entities::{
    branch, commit, commit_doc, doc_version, document, project, project_member, user,
};
use crate::services::{
    attachment, audit, diff, doc_write, heading,
    perm::{self, Role as ProjectRole},
    snapshot, vcs,
};
use crate::state::AppState;

#[derive(Clone)]
pub struct DocsServer {
    state: AppState,
    #[allow(dead_code)] // 宏生成的 `call_tool` 会读取它
    tool_router: ToolRouter<Self>,
}

/// Map any error convertible into an `AppError` (including `DbErr`) onto MCP.
fn err<E: Into<crate::error::AppError>>(e: E) -> McpError {
    let e: crate::error::AppError = e.into();
    let msg = e.to_string();
    match e {
        crate::error::AppError::NotFound(m) => McpError::resource_not_found(m, None),
        crate::error::AppError::Unauthorized(m) => McpError::invalid_request(m, None),
        crate::error::AppError::Forbidden(m) => McpError::invalid_params(m, None),
        crate::error::AppError::BadRequest(m) | crate::error::AppError::Conflict(m) => {
            McpError::invalid_params(m, None)
        }
        _ => McpError::internal_error(msg, None),
    }
}

fn to_result<T: Serialize>(v: &T) -> Result<CallToolResult, McpError> {
    let text = serde_json::to_string_pretty(v)
        .map_err(|e| McpError::internal_error(format!("serialize: {e}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

// ---------- tool parameters / outputs ----------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListProjectsArgs {
    /// Optional case-insensitive substring filter on name / slug / description.
    #[serde(default)]
    pub query: Option<String>,
    /// 1-based page number (default 1).
    #[serde(default)]
    pub page: Option<u64>,
    /// Page size, 1-50 (default 20).
    #[serde(default)]
    pub page_size: Option<u64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ProjectSummary {
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub owner: String,
    pub doc_count: usize,
    pub updated_at: String,
    /// Default branch name, if the project has one.
    pub default_branch: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProjectArgs {
    /// Project slug (as shown on the public homepage).
    pub project: String,
    /// Branch name; omit for the project's default branch.
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadDocArgs {
    pub project: String,
    /// Document path, e.g. "docs/arch/db.md". Provide this or `doc_id`.
    #[serde(default)]
    pub path: Option<String>,
    /// Document id (UUID). Provide this or `path`.
    #[serde(default)]
    pub doc_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    /// Read a specific version (UUID) instead of the branch head. The version
    /// must belong to the same document; use get_history to list versions.
    #[serde(default)]
    pub version_id: Option<String>,
    /// Read only one section: a heading slug (e.g. "installation") or its title.
    #[serde(default)]
    pub section: Option<String>,
    /// 1-based first line to return (used when `section` is absent).
    #[serde(default)]
    pub offset: Option<usize>,
    /// Maximum number of lines to return (1-5000, default 200 with offset).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DocSummary {
    pub id: String,
    pub path: String,
    pub title: String,
    pub size_bytes: i64,
    pub updated_at: String,
    /// Link to the reading view (absolute when APP_PUBLIC_BASE_URL is set).
    pub url: String,
    /// Tags from the document front matter.
    pub tags: Vec<String>,
    pub description: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DocList {
    pub project: String,
    pub branch: String,
    pub count: usize,
    pub documents: Vec<DocSummary>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DocContent {
    pub id: String,
    pub path: String,
    pub title: String,
    pub branch: String,
    pub url: String,
    pub commit_id: Option<String>,
    pub updated_at: String,
    pub version_id: Option<String>,
    /// True when this is the current version on the requested branch.
    pub is_current: bool,
    pub content: String,
    pub tags: Vec<String>,
    pub description: Option<String>,
    /// 1-based line of the first returned line.
    pub line_start: usize,
    /// 1-based line of the last returned line.
    pub line_end: usize,
    pub total_lines: usize,
    pub total_bytes: usize,
    /// True when the response was cut (byte cap or `limit`).
    pub truncated: bool,
    /// Heading title when `section` was used.
    pub section: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct OutlineHeading {
    pub level: u8,
    pub title: String,
    /// Anchor used by the reading view (pass it to `read_document.section`).
    pub slug: String,
    pub line: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DocOutline {
    pub id: String,
    pub path: String,
    pub title: String,
    pub branch: String,
    pub url: String,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub headings: Vec<OutlineHeading>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// Single project slug. Provide this or `projects`.
    #[serde(default)]
    pub project: Option<String>,
    /// Search several projects at once (merged and ranked together).
    #[serde(default)]
    pub projects: Option<Vec<String>>,
    /// Substring to look for (case-insensitive) in titles and body text.
    pub query: String,
    /// Only return documents with this front-matter tag (case-insensitive).
    /// `tag:xxx` inside `query` works as well.
    #[serde(default)]
    pub tag: Option<String>,
    /// Maximum matches to return, 1-50 (default 10).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Skip the first N ranked hits (default 0).
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SearchHit {
    pub project: String,
    pub id: String,
    pub path: String,
    pub title: String,
    /// Reading-view link; append `#anchor` when `anchor` is present.
    pub url: String,
    /// Heading slug of the section containing the first match.
    pub anchor: Option<String>,
    /// Heading title of the matched section.
    pub section: Option<String>,
    /// 1-based line range of the matched chunk.
    pub line_start: i32,
    pub line_end: i32,
    pub commit_id: Option<String>,
    pub updated_at: String,
    /// Relevance score used for ordering (higher is better).
    pub score: f64,
    /// Short window of text around the first match.
    pub snippet: String,
    /// Number of occurrences within the document.
    pub occurrences: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SearchResults {
    pub projects: Vec<String>,
    pub query: String,
    /// Total ranked hits before pagination.
    pub count: usize,
    pub offset: usize,
    pub returned: usize,
    pub truncated: bool,
    pub hits: Vec<SearchHit>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct BranchSummary {
    pub name: String,
    pub is_default: bool,
    pub head_commit_id: Option<String>,
    pub created_at: String,
    pub doc_count: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct BranchList {
    pub project: String,
    pub branches: Vec<BranchSummary>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct GraphNode {
    pub id: String,
    pub path: String,
    pub title: String,
    pub out_links: usize,
    pub in_links: usize,
    pub dangling: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct GraphEdge {
    pub source: String,
    pub target: Option<String>,
    pub raw_target: String,
    pub link_type: String,
    pub anchor: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct LinkGraph {
    pub project: String,
    pub branch: String,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub unreachable_count: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HistoryArgs {
    pub project: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub doc_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct HistoryItem {
    pub commit_id: String,
    pub message: String,
    pub commit_type: String,
    pub author: String,
    pub created_at: String,
    pub change_type: String,
    pub version_id: Option<String>,
    pub size_bytes: i64,
    /// True when this is the version currently on the branch head.
    pub current: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct HistoryResult {
    pub project: String,
    pub branch: String,
    pub document_id: String,
    pub path: String,
    pub count: usize,
    pub items: Vec<HistoryItem>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DiffArgs {
    pub project: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub doc_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    /// Older version; defaults to the version right before `to_version`.
    #[serde(default)]
    pub from_version: Option<String>,
    /// Newer version; defaults to the branch head.
    #[serde(default)]
    pub to_version: Option<String>,
    /// Unified diff context lines (default 3, max 20).
    #[serde(default)]
    pub context: Option<usize>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DiffResult {
    pub project: String,
    pub branch: String,
    pub path: String,
    pub from_version: Option<String>,
    pub to_version: Option<String>,
    pub from_updated_at: Option<String>,
    pub to_updated_at: Option<String>,
    pub diff: String,
    pub truncated: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AttachmentArgs {
    pub project: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub doc_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    /// List every attachment in the project (requires project membership).
    #[serde(default)]
    pub all: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AttachmentInfo {
    pub path: String,
    pub url: String,
    pub mime: String,
    pub size: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AttachmentResult {
    pub project: String,
    pub branch: String,
    pub count: usize,
    pub attachments: Vec<AttachmentInfo>,
    /// References in the document that do not match a stored attachment.
    pub missing: Vec<String>,
}

// ---------- write tools (scope=write) ----------

/// 局部替换：把 `old_text` 换成 `new_text`
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TextEdit {
    /// 要被替换的原文片段；默认必须在当前正文里恰好出现一次
    pub old_text: String,
    /// 替换后的文本（可为空字符串，表示删除）
    #[serde(default)]
    pub new_text: String,
    /// 允许 old_text 出现多处时全部替换
    #[serde(default)]
    pub replace_all: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SaveDocumentArgs {
    pub project: String,
    /// 文档路径，例如 "docs/arch/db.md"。`path` 与 `doc_id` 二选一。
    #[serde(default)]
    pub path: Option<String>,
    /// 文档 id（UUID）。`path` 与 `doc_id` 二选一。
    #[serde(default)]
    pub doc_id: Option<String>,
    /// 分支名；不传则写入项目的默认分支
    #[serde(default)]
    pub branch: Option<String>,
    /// 全量替换后的正文；与 `edits` 二选一
    #[serde(default)]
    pub content: Option<String>,
    /// 局部替换列表（按顺序应用）；与 `content` 二选一
    #[serde(default)]
    pub edits: Option<Vec<TextEdit>>,
    /// 乐观锁：必须等于当前 head 版本 id（来自 read_document），否则报冲突
    #[serde(default)]
    pub base_version_id: Option<String>,
    /// 提交信息（在历史里可见）
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateDocumentArgs {
    pub project: String,
    /// 新文档路径，例如 "docs/guide/new.md"
    pub path: String,
    /// 文档正文（Markdown）
    pub content: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MoveDocumentArgs {
    pub project: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub doc_id: Option<String>,
    /// 新路径（改名 / 移动）
    pub new_path: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteDocumentArgs {
    pub project: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub doc_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RevertDocumentArgs {
    pub project: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub doc_id: Option<String>,
    /// 回滚到该提交里的正文（来自 get_history）。与 `version_id` 二选一。
    #[serde(default)]
    pub commit_id: Option<String>,
    /// 回滚到该版本的内容（来自 get_history）。与 `commit_id` 二选一。
    #[serde(default)]
    pub version_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

// ---------- caller / scope ----------

/// 调用者身份：不带 token 只能看公开项目与已发布文档；
/// 带有效 token 时按该用户在该项目里的角色决定可见范围。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Caller {
    Anon,
    User(Uuid),
}

#[derive(Clone, Debug)]
struct CallerInfo {
    user_id: Option<Uuid>,
    token_prefix: Option<String>,
    client_ip: Option<String>,
    /// API token 的权限范围（read / write）；匿名调用为 None
    token_scope: Option<String>,
}

/// `call_tool` 统一完成鉴权后放进请求扩展，工具只消费结果，避免重复查 token。
#[derive(Clone, Debug)]
struct ResolvedCaller {
    caller: Caller,
    info: CallerInfo,
}

impl ResolvedCaller {
    /// 是否允许调用写工具：必须带 write scope 的 token
    fn can_write(&self) -> bool {
        matches!(self.caller, Caller::User(_))
            && self.info.token_scope.as_deref() == Some(crate::services::api_token::SCOPE_WRITE)
    }
}

fn client_ip(parts: &Parts) -> Option<String> {
    parts
        .headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            parts
                .headers
                .get("x-real-ip")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
        })
        // 直连（没有反向代理头）时用 TCP 连接信息兜底
        .or_else(|| {
            parts
                .extensions
                .get::<ConnectInfo<std::net::SocketAddr>>()
                .map(|ci| ci.0.ip().to_string())
        })
}

/// 从 `Authorization: Bearer <token>` 解析调用者。
/// token 无效直接报错，不静默降级成匿名（否则用户会以为自己在用私有数据）。
async fn caller(state: &AppState, parts: &Parts) -> Result<(Caller, CallerInfo), McpError> {
    let ip = client_ip(parts);
    let Some(raw) = parts.headers.get(axum::http::header::AUTHORIZATION) else {
        return Ok((
            Caller::Anon,
            CallerInfo {
                user_id: None,
                token_prefix: None,
                client_ip: ip,
                token_scope: None,
            },
        ));
    };
    let text = raw
        .to_str()
        .map_err(|_| McpError::invalid_request("invalid Authorization header", None))?;
    let token = text
        .strip_prefix("Bearer ")
        .or_else(|| text.strip_prefix("bearer "))
        .ok_or_else(|| McpError::invalid_request("Authorization must be `Bearer <token>`", None))?;

    match crate::services::api_token::resolve_auth(&state.db, token).await {
        Ok(Some(auth)) => {
            let uid = auth.user_id;
            // 被禁用的账号连 API token 也一并失效
            let u = crate::services::auth::load_user(&state.db, uid)
                .await
                .map_err(err)?;
            if !u.enabled {
                return Err(McpError::invalid_request("account disabled", None));
            }
            Ok((
                Caller::User(uid),
                CallerInfo {
                    user_id: Some(uid),
                    token_prefix: Some(crate::services::api_token::display_prefix(token)),
                    client_ip: ip,
                    token_scope: Some(auth.scope),
                },
            ))
        }
        Ok(None) => Err(McpError::invalid_request(
            "invalid API token (create one in Settings → API token)",
            None,
        )),
        Err(e) => Err(err(e)),
    }
}

fn parts_of(context: &RequestContext<RoleServer>) -> Option<&Parts> {
    context.extensions.get::<Parts>()
}

struct Scope {
    proj: project::Model,
    br: branch::Model,
    /// 项目成员（Reader 及以上）可以看到未发布文档
    with_unpublished: bool,
}

/// 解析项目 + 分支，并判断调用者能否看到未发布文档（项目成员可以）。
async fn scope(
    state: &AppState,
    project_slug: &str,
    branch_name: Option<&str>,
    caller: Caller,
) -> Result<Scope, McpError> {
    let slug = project_slug.trim();
    let proj = perm::get_project(&state.db, slug).await.map_err(err)?;
    let role = match caller {
        Caller::Anon => {
            if proj.visibility == "public" {
                ProjectRole::Public
            } else {
                ProjectRole::None
            }
        }
        Caller::User(id) => perm::project_role(&state.db, &proj, id)
            .await
            .map_err(err)?,
    };
    if role < ProjectRole::Public {
        return Err(McpError::resource_not_found(
            format!("project '{slug}' not found"),
            None,
        ));
    }
    let br = match branch_name {
        Some(_) => vcs::resolve_branch(&state.db, &proj, branch_name)
            .await
            .map_err(err)?,
        None => vcs::resolve_branch(&state.db, &proj, None)
            .await
            .map_err(err)?,
    };
    Ok(Scope {
        proj,
        br,
        with_unpublished: role >= ProjectRole::Reader,
    })
}

async fn load_snapshot(
    state: &AppState,
    scope: &Scope,
) -> Result<Arc<snapshot::Snapshot>, McpError> {
    snapshot::load(state, scope.proj.id, scope.br.id, scope.br.head_commit_id)
        .await
        .map_err(err)
}

/// 只统计文档数量，不加载全文（列表页用，避免为计数拉取整个知识库）。
async fn count_docs(
    state: &AppState,
    project_id: Uuid,
    head: Option<Uuid>,
    published_only: bool,
) -> Result<usize, McpError> {
    let graph = vcs::CommitGraph::load(&state.db, project_id)
        .await
        .map_err(crate::error::AppError::from)
        .map_err(err)?;
    let states = vcs::branch_doc_states(&state.db, &graph, head)
        .await
        .map_err(crate::error::AppError::from)
        .map_err(err)?;
    let alive: Vec<Uuid> = states
        .values()
        .filter(|s| s.change_type != "deleted")
        .map(|s| s.document_id)
        .collect();
    if alive.is_empty() {
        return Ok(0);
    }
    let mut q = document::Entity::find()
        .filter(document::Column::ProjectId.eq(project_id))
        .filter(document::Column::Id.is_in(alive));
    if published_only {
        q = q.filter(document::Column::Published.eq(true));
    }
    Ok(q.count(&state.db)
        .await
        .map_err(crate::error::AppError::from)
        .map_err(err)? as usize)
}

/// 当前调用者在项目中能看到的文档 id 集合。
async fn visible_ids(
    state: &AppState,
    scope: &Scope,
    snap: &snapshot::Snapshot,
) -> Result<HashSet<Uuid>, McpError> {
    if scope.with_unpublished {
        return Ok(snap.docs.iter().map(|d| d.id).collect());
    }
    let published = snapshot::published_ids(state, scope.proj.id)
        .await
        .map_err(err)?;
    Ok(snap
        .docs
        .iter()
        .filter(|d| published.contains(&d.id))
        .map(|d| d.id)
        .collect())
}

fn doc_url(state: &AppState, slug: &str, path: &str, internal: bool) -> String {
    let prefix = if internal { "/p/" } else { "/pub/" };
    let rel = format!("{prefix}{slug}/view/{}", encode_path(path));
    match &state.cfg.public_base_url {
        Some(base) if !base.trim().is_empty() => {
            format!("{}{}", base.trim().trim_end_matches('/'), rel)
        }
        _ => rel,
    }
}

fn encode_path(path: &str) -> String {
    use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
    // 保留 `/`，只编码会破坏 URL 的字符
    const SET: &AsciiSet = &CONTROLS
        .add(b' ')
        .add(b'"')
        .add(b'#')
        .add(b'?')
        .add(b'%')
        .add(b'<')
        .add(b'>')
        .add(b'\\')
        .add(b'^')
        .add(b'`')
        .add(b'{')
        .add(b'}')
        .add(b'|');
    utf8_percent_encode(path, SET).to_string()
}

fn decode_path(path: &str) -> String {
    percent_encoding::percent_decode_str(path)
        .decode_utf8_lossy()
        .to_string()
}

/// 一次工具调用的审计记录。
///
/// `call_tool` 在调用前后各执行一次：`finish` 写入真实结果；如果实现 panic
/// 或提前返回，`Drop` 兜底写一条失败记录，保证不会静默丢失。
struct ToolAudit<'a> {
    state: &'a AppState,
    info: CallerInfo,
    tool: String,
    project: Option<String>,
    detail: Option<String>,
    written: bool,
}

impl<'a> ToolAudit<'a> {
    fn new(
        state: &'a AppState,
        info: CallerInfo,
        tool: impl Into<String>,
        project: Option<String>,
        detail: Option<String>,
    ) -> Self {
        Self {
            state,
            info,
            tool: tool.into(),
            project,
            detail,
            written: false,
        }
    }

    /// resources / prompts 在入口才完成鉴权，成功后把调用者补进审计。
    fn set_info(&mut self, info: &CallerInfo) {
        self.info = info.clone();
    }

    fn write(&mut self, ok: bool, error: Option<String>) {
        if self.written {
            return;
        }
        self.written = true;
        audit::record(
            self.state,
            audit::AuditEntry {
                user_id: self.info.user_id,
                token_prefix: self.info.token_prefix.clone(),
                client_ip: self.info.client_ip.clone(),
                tool: self.tool.clone(),
                project: self.project.clone(),
                detail: self.detail.clone(),
                ok,
                error,
            },
        );
    }

    fn finish<T>(mut self, result: &Result<T, McpError>) {
        match result {
            Ok(_) => self.write(true, None),
            Err(e) => self.write(false, Some(e.message.to_string())),
        }
    }
}

impl Drop for ToolAudit<'_> {
    fn drop(&mut self) {
        if !self.written {
            let panicking = std::thread::panicking();
            self.write(!panicking, panicking.then(|| "tool panicked".to_string()));
        }
    }
}

/// 从工具参数里提取项目 slug（跨项目检索时取前几个）。
fn audit_project(args: &Option<serde_json::Map<String, serde_json::Value>>) -> Option<String> {
    let a = args.as_ref()?;
    if let Some(p) = a.get("project").and_then(|v| v.as_str()) {
        if !p.trim().is_empty() {
            return Some(p.to_string());
        }
    }
    a.get("projects")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|v| v.as_str())
                .take(10)
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty())
}

/// 支持在 query 里写 `tag:xxx`（可与关键词混用），显式 `tag` 参数优先。
fn split_tag_query(q: &str) -> (String, Option<String>) {
    let mut words = Vec::new();
    let mut tag = None;
    for part in q.split_whitespace() {
        if let Some(t) = part.strip_prefix("tag:") {
            let t = t.trim_matches('"').trim();
            if !t.is_empty() {
                tag = Some(t.to_string());
            }
        } else {
            words.push(part);
        }
    }
    (words.join(" "), tag)
}

/// 从工具参数里提取一小段可读摘要，不落文档正文。
fn audit_detail(args: &Option<serde_json::Map<String, serde_json::Value>>) -> Option<String> {
    let a = args.as_ref()?;
    let mut out = Vec::new();
    for key in [
        "query",
        "path",
        "new_path",
        "section",
        "doc_id",
        "branch",
        "commit_id",
        "version_id",
        "offset",
        "limit",
    ] {
        match a.get(key) {
            Some(serde_json::Value::String(s)) if !s.is_empty() => out.push(format!("{key}={s}")),
            Some(serde_json::Value::Number(n)) => out.push(format!("{key}={n}")),
            _ => {}
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join(" "))
    }
}

fn ts(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339()
}

// ---------- write tool helpers ----------

/// 写工具入口校验：必须带 `scope=write` 的 API token，且在项目中至少是 Editor。
async fn write_scope(
    state: &AppState,
    project_slug: &str,
    branch_name: Option<&str>,
    resolved: &ResolvedCaller,
) -> Result<(Scope, Uuid), McpError> {
    let uid = match resolved.caller {
        Caller::User(id) => id,
        Caller::Anon => {
            return Err(McpError::invalid_params(
                "write tools require an API token with scope=write (create one in Settings → API token) sent as `Authorization: Bearer mdocs_...`",
                None,
            ))
        }
    };
    if !resolved.can_write() {
        return Err(McpError::invalid_params(
            "this API token is read-only (scope=read); create a token with scope=write in Settings → API token to edit documents",
            None,
        ));
    }
    let sc = scope(state, project_slug, branch_name, Caller::User(uid)).await?;
    let role = perm::project_role(&state.db, &sc.proj, uid)
        .await
        .map_err(err)?;
    if role < ProjectRole::Editor {
        return Err(McpError::invalid_params(
            format!(
                "permission denied: you need the Editor role on project '{}'",
                sc.proj.slug
            ),
            None,
        ));
    }
    Ok((sc, uid))
}

/// 写工具定位文档：按 `path` / `doc_id` 在当前分支快照里找存活文档。
async fn target_doc(
    state: &AppState,
    sc: &Scope,
    project: &str,
    path: Option<&str>,
    doc_id: Option<&str>,
) -> Result<snapshot::DocSnapshot, McpError> {
    if path.is_none() && doc_id.is_none() {
        return Err(McpError::invalid_params(
            "provide either `path` or `doc_id`",
            None,
        ));
    }
    let id = doc_id
        .map(|s| Uuid::parse_str(s.trim()))
        .transpose()
        .map_err(|_| McpError::invalid_params("doc_id must be a UUID", None))?;
    let snap = load_snapshot(state, sc).await?;
    snap.find_doc(path, id).cloned().ok_or_else(|| {
        McpError::resource_not_found(
            format!(
                "no document matches in project '{project}' (use list_documents to see valid paths)",
            ),
            None,
        )
    })
}

/// 截断片段用于错误提示，避免把整段正文回显到错误里。
fn preview_text(s: &str) -> String {
    let one_line: String = s.chars().take(80).collect();
    if one_line.chars().count() < s.chars().count() {
        format!("{one_line}…")
    } else {
        one_line
    }
}

/// 顺序应用局部替换：`old_text` 默认必须当前正文里唯一出现，
/// `replace_all=true` 时允许出现多处并全部替换。
fn apply_edits(content: &str, edits: &[TextEdit]) -> Result<(String, usize), McpError> {
    let mut text = content.to_string();
    let mut applied = 0usize;
    for (i, e) in edits.iter().enumerate() {
        if e.old_text.is_empty() {
            return Err(McpError::invalid_params(
                format!("edits[{i}].old_text must not be empty"),
                None,
            ));
        }
        let count = text.matches(&e.old_text).count();
        if count == 0 {
            return Err(McpError::invalid_params(
                format!(
                    "edits[{i}].old_text not found in the current content: {:?} (read the document again; earlier edits may have changed the text)",
                    preview_text(&e.old_text)
                ),
                None,
            ));
        }
        if count > 1 && !e.replace_all {
            return Err(McpError::invalid_params(
                format!(
                    "edits[{i}].old_text matches {count} places; add more context to make it unique, or set replace_all=true"
                ),
                None,
            ));
        }
        text = if e.replace_all {
            text.replace(&e.old_text, &e.new_text)
        } else {
            text.replacen(&e.old_text, &e.new_text, 1)
        };
        applied += 1;
    }
    Ok((text, applied))
}

/// 从 Markdown 中提取相对图片/链接目标（附件候选）。
fn referenced_assets(content: &str) -> Vec<String> {
    let arena = comrak::Arena::new();
    let root = comrak::parse_document(&arena, content, &comrak::Options::default());
    let mut out = Vec::new();
    for node in root.descendants() {
        let data = node.data.borrow();
        let url = match &data.value {
            comrak::nodes::NodeValue::Image(l) | comrak::nodes::NodeValue::Link(l) => l.url.clone(),
            _ => continue,
        };
        drop(data);
        let url = url.trim();
        if url.is_empty()
            || url.starts_with('#')
            || url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("mailto:")
            || url.starts_with("data:")
        {
            continue;
        }
        let target = url.split('#').next().unwrap_or(url).trim();
        // 文档之间的相对链接不是附件
        if target.is_empty() || target.ends_with(".md") || target.ends_with(".markdown") {
            continue;
        }
        out.push(target.to_string());
    }
    out.sort();
    out.dedup();
    out
}

fn attachment_url(state: &AppState, project_id: Uuid, path: &str) -> String {
    let rel = format!("/uploads/attachments/{project_id}/{}", encode_path(path));
    match &state.cfg.public_base_url {
        Some(base) if !base.trim().is_empty() => {
            format!("{}{}", base.trim().trim_end_matches('/'), rel)
        }
        _ => rel,
    }
}

async fn attachment_info(state: &AppState, project_id: Uuid, path: &str) -> AttachmentInfo {
    let full = state
        .cfg
        .attachments_dir()
        .join(project_id.to_string())
        .join(path);
    let size = tokio::fs::metadata(&full)
        .await
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    AttachmentInfo {
        path: path.to_string(),
        url: attachment_url(state, project_id, path),
        mime: mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string(),
        size,
    }
}

async fn previous_version(
    db: &sea_orm::DatabaseConnection,
    doc_id: Uuid,
    to: Uuid,
) -> Result<Option<Uuid>, sea_orm::DbErr> {
    let versions = doc_version::Entity::find()
        .filter(doc_version::Column::DocumentId.eq(doc_id))
        .order_by_desc(doc_version::Column::CreatedAt)
        .all(db)
        .await?;
    let pos = versions.iter().position(|v| v.id == to);
    Ok(pos.and_then(|i| versions.get(i + 1)).map(|v| v.id))
}

// ---------- tools ----------

#[tool_router]
impl DocsServer {
    pub fn new(state: AppState) -> Self {
        Self {
            state,
            tool_router: Self::tool_router(),
        }
    }

    /// List documentation projects available as knowledge bases.
    #[tool(
        name = "list_projects",
        description = "List documentation projects. Without an API token only public projects are returned; pass `Authorization: Bearer <token>` (create one in Settings → API token) to also see the projects you are a member of."
    )]
    async fn list_projects(
        &self,
        Parameters(args): Parameters<ListProjectsArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let caller = resolved.caller;
        let page = args.page.unwrap_or(1).max(1);
        let page_size = args.page_size.unwrap_or(20).clamp(1, 50);

        let mut visible = sea_orm::Condition::any().add(project::Column::Visibility.eq("public"));
        if let Caller::User(uid) = caller {
            let member_of: Vec<Uuid> = project_member::Entity::find()
                .filter(project_member::Column::UserId.eq(uid))
                .all(&self.state.db)
                .await
                .map_err(err)?
                .into_iter()
                .map(|m| m.project_id)
                .collect();
            visible = visible.add(project::Column::OwnerId.eq(uid));
            if !member_of.is_empty() {
                visible = visible.add(project::Column::Id.is_in(member_of));
            }
        }

        let mut cond = sea_orm::Condition::all().add(visible);
        if let Some(kw) = args
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let like = format!("%{kw}%");
            cond = cond.add(
                sea_orm::Condition::any()
                    .add(project::Column::Name.like(&like))
                    .add(project::Column::Slug.like(&like))
                    .add(project::Column::Description.like(&like)),
            );
        }

        let total = project::Entity::find()
            .filter(cond.clone())
            .count(&self.state.db)
            .await
            .map_err(crate::error::AppError::from)
            .map_err(err)? as usize;

        let rows = project::Entity::find()
            .filter(cond)
            .order_by_desc(project::Column::UpdatedAt)
            .paginate(&self.state.db, page_size)
            .fetch_page(page - 1)
            .await
            .map_err(crate::error::AppError::from)
            .map_err(err)?;

        let mut projects = Vec::with_capacity(rows.len());
        for p in rows {
            let role = match caller {
                Caller::Anon => ProjectRole::Public,
                Caller::User(id) => perm::project_role(&self.state.db, &p, id)
                    .await
                    .map_err(err)?,
            };
            if role < ProjectRole::Public {
                continue;
            }
            let br = match p.default_branch_id {
                Some(bid) => branch::Entity::find_by_id(bid)
                    .one(&self.state.db)
                    .await
                    .map_err(crate::error::AppError::from)
                    .map_err(err)?,
                None => None,
            };
            let doc_count = match &br {
                Some(br) => {
                    count_docs(
                        &self.state,
                        p.id,
                        br.head_commit_id,
                        role < ProjectRole::Reader,
                    )
                    .await?
                }
                None => 0,
            };
            projects.push(ProjectSummary {
                slug: p.slug.clone(),
                name: p.name.clone(),
                description: p.description.clone(),
                owner: crate::routes::public::display_name(&self.state, p.owner_id)
                    .await
                    .map_err(err)?,
                doc_count,
                updated_at: ts(p.updated_at),
                default_branch: br.map(|b| b.name),
            });
        }

        to_result(&serde_json::json!({
            "total": total,
            "page": page,
            "page_size": page_size,
            "projects": projects,
        }))
    }

    /// List the branches of a project.
    #[tool(
        name = "list_branches",
        description = "List the branches of a project. Use a branch name in the other tools to read a non-default version of the docs."
    )]
    async fn list_branches(
        &self,
        Parameters(args): Parameters<ProjectArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let caller = resolved.caller;
        let sc = scope(&self.state, &args.project, args.branch.as_deref(), caller).await?;
        let rows = branch::Entity::find()
            .filter(branch::Column::ProjectId.eq(sc.proj.id))
            .order_by_desc(branch::Column::IsDefault)
            .order_by_asc(branch::Column::Name)
            .all(&self.state.db)
            .await
            .map_err(crate::error::AppError::from)
            .map_err(err)?;

        let mut branches = Vec::with_capacity(rows.len());
        for b in rows.iter().take(50) {
            let count = count_docs(
                &self.state,
                sc.proj.id,
                b.head_commit_id,
                !sc.with_unpublished,
            )
            .await?;
            branches.push(BranchSummary {
                name: b.name.clone(),
                is_default: b.is_default,
                head_commit_id: b.head_commit_id.map(|v| v.to_string()),
                created_at: ts(b.created_at),
                doc_count: count,
            });
        }

        to_result(&BranchList {
            project: sc.proj.slug,
            branches,
        })
    }

    /// List the documents of a project (the knowledge base index).
    #[tool(
        name = "list_documents",
        description = "List the documents of a project. Returns path, title, size and a reading URL for each document so you can pick what to read next."
    )]
    async fn list_documents(
        &self,
        Parameters(args): Parameters<ProjectArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let caller = resolved.caller;
        let sc = scope(&self.state, &args.project, args.branch.as_deref(), caller).await?;
        let snap = load_snapshot(&self.state, &sc).await?;
        let visible = visible_ids(&self.state, &sc, &snap).await?;
        let internal = sc.with_unpublished;
        let version_ids: Vec<Uuid> = snap
            .docs
            .iter()
            .filter(|d| visible.contains(&d.id))
            .filter_map(|d| d.version_id)
            .collect();
        let tags = crate::services::metadata::tags_for_versions(&self.state.db, &version_ids)
            .await
            .map_err(crate::error::AppError::from)
            .map_err(err)?;
        let descriptions =
            crate::services::metadata::descriptions_for_versions(&self.state.db, &version_ids)
                .await
                .map_err(crate::error::AppError::from)
                .map_err(err)?;

        let documents: Vec<DocSummary> = snap
            .docs
            .iter()
            .filter(|d| visible.contains(&d.id))
            .map(|d| DocSummary {
                id: d.id.to_string(),
                path: d.path.clone(),
                title: d.title.clone(),
                size_bytes: d.size_bytes,
                updated_at: ts(d.updated_at),
                url: doc_url(&self.state, &sc.proj.slug, &d.path, internal),
                tags: d
                    .version_id
                    .and_then(|v| tags.get(&v).cloned())
                    .unwrap_or_default(),
                description: d
                    .version_id
                    .and_then(|v| descriptions.get(&v).cloned())
                    .flatten(),
            })
            .collect();

        to_result(&DocList {
            project: sc.proj.slug,
            branch: sc.br.name,
            count: documents.len(),
            documents,
        })
    }

    /// List front-matter tags with document counts.
    #[tool(
        name = "list_tags",
        description = "List tags found in the front matter of the project's documents, with document counts. Use `tag` in search_documents to filter."
    )]
    async fn list_tags(
        &self,
        Parameters(args): Parameters<ProjectArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let caller = resolved.caller;
        let sc = scope(&self.state, &args.project, args.branch.as_deref(), caller).await?;
        let snap = load_snapshot(&self.state, &sc).await?;
        let visible = visible_ids(&self.state, &sc, &snap).await?;
        let version_ids: Vec<Uuid> = snap
            .docs
            .iter()
            .filter(|d| visible.contains(&d.id))
            .filter_map(|d| d.version_id)
            .collect();
        let tags = crate::services::metadata::tag_counts(&self.state.db, &version_ids)
            .await
            .map_err(crate::error::AppError::from)
            .map_err(err)?;
        let items: Vec<serde_json::Value> = tags
            .into_iter()
            .map(|(tag, count)| serde_json::json!({ "tag": tag, "count": count }))
            .collect();
        to_result(&serde_json::json!({
            "project": sc.proj.slug,
            "branch": sc.br.name,
            "count": items.len(),
            "tags": items,
        }))
    }

    /// Return the heading tree of one document.
    #[tool(
        name = "get_document_outline",
        description = "Return the heading outline (level, title, anchor, line) of one document. Use it before read_document(section=...) to read only the relevant part."
    )]
    async fn get_document_outline(
        &self,
        Parameters(args): Parameters<ReadDocArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let caller = resolved.caller;
        if args.path.is_none() && args.doc_id.is_none() {
            return Err(McpError::invalid_params(
                "provide either `path` or `doc_id`",
                None,
            ));
        }
        let sc = scope(&self.state, &args.project, args.branch.as_deref(), caller).await?;
        let snap = load_snapshot(&self.state, &sc).await?;
        let visible = visible_ids(&self.state, &sc, &snap).await?;
        let id = args
            .doc_id
            .as_deref()
            .map(|s| Uuid::parse_str(s.trim()))
            .transpose()
            .map_err(|_| McpError::invalid_params("doc_id must be a UUID", None))?;
        let doc = snap
            .find_doc(args.path.as_deref(), id)
            .filter(|d| visible.contains(&d.id))
            .ok_or_else(|| {
                McpError::resource_not_found(
                    format!(
                        "no document matches in project '{}' (use list_documents to see valid paths)",
                        args.project
                    ),
                    None,
                )
            })?;

        let headings = heading::outline(&doc.content)
            .into_iter()
            .map(|h| OutlineHeading {
                level: h.level,
                title: h.title,
                slug: h.slug,
                line: h.line,
            })
            .collect();

        to_result(&DocOutline {
            id: doc.id.to_string(),
            path: doc.path.clone(),
            title: doc.title.clone(),
            branch: sc.br.name.clone(),
            url: doc_url(&self.state, &sc.proj.slug, &doc.path, sc.with_unpublished),
            total_lines: heading::line_count(&doc.content),
            total_bytes: doc.content.len(),
            headings,
        })
    }

    /// Read one document, in full or by section / line range.
    #[tool(
        name = "read_document",
        description = "Read a document by path or id. Pass `section` (a heading slug from get_document_outline) to read just that section, or `offset`/`limit` for a line range. The response reports total_lines/total_bytes/truncated so you can page through large documents."
    )]
    async fn read_document(
        &self,
        Parameters(args): Parameters<ReadDocArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let caller = resolved.caller;
        if args.path.is_none() && args.doc_id.is_none() {
            return Err(McpError::invalid_params(
                "provide either `path` or `doc_id`",
                None,
            ));
        }
        let sc = scope(&self.state, &args.project, args.branch.as_deref(), caller).await?;
        let snap = load_snapshot(&self.state, &sc).await?;
        let visible = visible_ids(&self.state, &sc, &snap).await?;
        let id = args
            .doc_id
            .as_deref()
            .map(|s| Uuid::parse_str(s.trim()))
            .transpose()
            .map_err(|_| McpError::invalid_params("doc_id must be a UUID", None))?;
        let doc = snap
            .find_doc(args.path.as_deref(), id)
            .filter(|d| visible.contains(&d.id))
            .ok_or_else(|| {
                McpError::resource_not_found(
                    format!(
                        "no document matches in project '{}' (use list_documents to see valid paths)",
                        args.project
                    ),
                    None,
                )
            })?;

        let head_vid = doc.version_id;
        let requested_vid = args
            .version_id
            .as_deref()
            .map(|s| Uuid::parse_str(s.trim()))
            .transpose()
            .map_err(|_| McpError::invalid_params("version_id must be a UUID", None))?;
        let (content, updated_at, version_id, is_current) = if let Some(vid) = requested_vid {
            let ver = crate::entities::doc_version::Entity::find_by_id(vid)
                .one(&self.state.db)
                .await
                .map_err(crate::error::AppError::from)
                .map_err(err)?
                .filter(|v| v.document_id == doc.id)
                .ok_or_else(|| {
                    McpError::resource_not_found(
                        format!("version {vid} does not belong to this document"),
                        None,
                    )
                })?;
            (
                ver.content,
                ver.created_at,
                Some(vid),
                Some(vid) == head_vid,
            )
        } else {
            (doc.content.clone(), doc.updated_at, head_vid, true)
        };

        let total_lines = heading::line_count(&content).max(1);
        let total_bytes = content.len();
        let (mut body, line_start, line_end, section_title, truncated) =
            if let Some(sel) = args.section.as_deref().filter(|s| !s.trim().is_empty()) {
                match heading::section_range(&content, sel) {
                    Some((s, e, h)) => (
                        heading::slice_lines(&content, s, e),
                        s,
                        e,
                        Some(h.title),
                        false,
                    ),
                    None => {
                        let available: Vec<String> = heading::outline(&content)
                            .into_iter()
                            .take(12)
                            .map(|h| h.slug)
                            .collect();
                        return Err(McpError::invalid_params(
                            format!(
                                "section '{sel}' not found; available anchors: {}",
                                available.join(", ")
                            ),
                            None,
                        ));
                    }
                }
            } else if args.offset.is_some() || args.limit.is_some() {
                let start = args.offset.unwrap_or(1).max(1);
                let limit = args.limit.unwrap_or(200).clamp(1, 5000);
                let end = start.saturating_add(limit - 1).min(total_lines);
                (
                    heading::slice_lines(&content, start, end),
                    start,
                    end,
                    None,
                    end < total_lines || start > 1,
                )
            } else {
                let (text, cut) =
                    heading::truncate_bytes(&content, self.state.cfg.mcp_max_content_bytes);
                (text, 1, total_lines, None, cut)
            };

        // 显式指定的行区间也受字节上限保护，避免一个巨大的 section 撑爆上下文。
        let (capped, cap_cut) =
            heading::truncate_bytes(&body, self.state.cfg.mcp_max_content_bytes);
        body = capped;

        let (tags, description) = if let Some(vid) = doc.version_id {
            let mut tags_map = crate::services::metadata::tags_for_versions(&self.state.db, &[vid])
                .await
                .map_err(crate::error::AppError::from)
                .map_err(err)?;
            let mut desc_map =
                crate::services::metadata::descriptions_for_versions(&self.state.db, &[vid])
                    .await
                    .map_err(crate::error::AppError::from)
                    .map_err(err)?;
            (
                tags_map.remove(&vid).unwrap_or_default(),
                desc_map.remove(&vid).flatten(),
            )
        } else {
            (Vec::new(), None)
        };

        to_result(&DocContent {
            id: doc.id.to_string(),
            path: doc.path.clone(),
            title: doc.title.clone(),
            branch: sc.br.name.clone(),
            url: doc_url(&self.state, &sc.proj.slug, &doc.path, sc.with_unpublished),
            commit_id: if is_current {
                sc.br.head_commit_id.map(|v| v.to_string())
            } else {
                None
            },
            updated_at: ts(updated_at),
            version_id: version_id.map(|v| v.to_string()),
            is_current,
            content: body,
            tags,
            description,
            line_start,
            line_end,
            total_lines,
            total_bytes,
            truncated: truncated || cap_cut,
            section: section_title,
        })
    }

    /// Full-text search across one or more projects.
    #[tool(
        name = "search_documents",
        description = "Search one project (`project`) or several at once (`projects`) by keyword. Hits are ranked by relevance and include a reading URL, heading anchor, commit id and score; use `offset` to page."
    )]
    async fn search_documents(
        &self,
        Parameters(args): Parameters<SearchArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let caller = resolved.caller;
        let raw_q = args.query.trim();
        let (text_q, inline_tag) = split_tag_query(raw_q);
        let tag_filter = args
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or(inline_tag);
        let q = if text_q.is_empty() {
            tag_filter.as_deref().unwrap_or(raw_q)
        } else {
            text_q.as_str()
        };
        if q.is_empty() {
            return Err(McpError::invalid_params("query must not be empty", None));
        }
        let targets: Vec<String> = match (&args.projects, &args.project) {
            (Some(list), _) if !list.is_empty() => list.clone(),
            (_, Some(p)) if !p.trim().is_empty() => vec![p.clone()],
            _ => {
                return Err(McpError::invalid_params(
                    "provide `project` or `projects`",
                    None,
                ))
            }
        };
        let limit = args.limit.unwrap_or(10).clamp(1, 50);
        let offset = args.offset.unwrap_or(0).min(2000);

        // 混合检索：配置了 embedding 时先取查询向量；失败则自动降级为 BM25
        let query_vec =
            match crate::services::embedding::EmbeddingClient::from_config(&self.state.cfg) {
                Some(client) => match client.embed_query(q).await {
                    Ok(v) => Some(v),
                    Err(e) => {
                        tracing::warn!("embedding query failed, falling back to BM25: {e}");
                        None
                    }
                },
                None => None,
            };
        let embedding_model = self.state.cfg.embedding.model.clone();

        let mut hits: Vec<SearchHit> = Vec::new();
        let mut seen_projects = Vec::new();
        for slug in targets.iter().take(20) {
            let sc = match scope(&self.state, slug, args.branch.as_deref(), caller).await {
                Ok(s) => s,
                // 跨项目检索时，无权限的项目静默跳过；单项目时照常报错。
                Err(_) if targets.len() > 1 => continue,
                Err(e) => return Err(e),
            };
            seen_projects.push(sc.proj.slug.clone());
            let snap = load_snapshot(&self.state, &sc).await?;
            let visible = visible_ids(&self.state, &sc, &snap).await?;
            let internal = sc.with_unpublished;
            let mut version_ids: Vec<Uuid> = snap
                .docs
                .iter()
                .filter(|d| visible.contains(&d.id))
                .filter_map(|d| d.version_id)
                .collect();
            if version_ids.is_empty() {
                continue;
            }
            if let Some(tag) = tag_filter.as_deref() {
                let allowed =
                    crate::services::metadata::versions_with_tag(&self.state.db, &version_ids, tag)
                        .await
                        .map_err(crate::error::AppError::from)
                        .map_err(err)?;
                version_ids.retain(|v| allowed.contains(v));
                if version_ids.is_empty() {
                    continue;
                }
            }
            // 回填尚未完成时，先为本次可见版本建索引
            crate::services::index::ensure_versions(&self.state.db, &version_ids)
                .await
                .map_err(crate::error::AppError::from)
                .map_err(err)?;

            let found = crate::services::search_index::search_hybrid(
                &self.state.db,
                &version_ids,
                q,
                (limit + offset).max(10),
                0,
                query_vec.as_deref(),
                if query_vec.is_some() {
                    Some(embedding_model.as_str())
                } else {
                    None
                },
            )
            .await
            .map_err(crate::error::AppError::from)
            .map_err(err)?;

            // 同一篇文档的同一节只保留最高分的 chunk，避免重复 path
            let mut best: HashMap<(Uuid, Option<String>), crate::services::search_index::Hit> =
                HashMap::new();
            for h in found {
                let key = (h.document_id, h.anchor.clone());
                match best.get(&key) {
                    Some(prev) if prev.score >= h.score => {}
                    _ => {
                        best.insert(key, h);
                    }
                }
            }
            for h in best.into_values() {
                let Some(d) = snap.doc_by_id(h.document_id) else {
                    continue;
                };
                hits.push(SearchHit {
                    project: sc.proj.slug.clone(),
                    id: d.id.to_string(),
                    path: d.path.clone(),
                    title: d.title.clone(),
                    url: doc_url(&self.state, &sc.proj.slug, &d.path, internal),
                    anchor: h.anchor.clone(),
                    section: h.heading.clone(),
                    line_start: h.start_line,
                    line_end: h.end_line,
                    commit_id: sc.br.head_commit_id.map(|v| v.to_string()),
                    updated_at: ts(d.updated_at),
                    score: h.score,
                    snippet: h.snippet,
                    occurrences: 1,
                });
            }
        }

        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.path.cmp(&b.path))
        });
        let total = hits.len();
        let page: Vec<SearchHit> = hits.into_iter().skip(offset).take(limit).collect();

        to_result(&SearchResults {
            projects: seen_projects,
            query: q.to_string(),
            count: total,
            offset,
            returned: page.len(),
            truncated: offset + page.len() < total,
            hits: page,
        })
    }

    /// Link graph between the documents (the knowledge graph).
    #[tool(
        name = "get_link_graph",
        description = "Return the directed link graph between the documents of a project, useful for navigating related documents and spotting dangling links."
    )]
    async fn get_link_graph(
        &self,
        Parameters(args): Parameters<ProjectArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let caller = resolved.caller;
        let sc = scope(&self.state, &args.project, args.branch.as_deref(), caller).await?;
        let snap = load_snapshot(&self.state, &sc).await?;
        let visible = visible_ids(&self.state, &sc, &snap).await?;
        let docs: Vec<&snapshot::DocSnapshot> = snap
            .docs
            .iter()
            .filter(|d| visible.contains(&d.id))
            .collect();
        let idx: HashMap<Uuid, usize> = docs.iter().enumerate().map(|(i, d)| (d.id, i)).collect();

        let edges: Vec<&snapshot::EdgeSnapshot> = snap
            .edges
            .iter()
            .filter(|e| idx.contains_key(&e.source_doc_id))
            .collect();

        let mut out = vec![0usize; docs.len()];
        let mut inn = vec![0usize; docs.len()];
        let mut dangling = vec![0usize; docs.len()];
        for e in &edges {
            if let Some(si) = idx.get(&e.source_doc_id) {
                out[*si] += 1;
                if e.target_doc_id.is_none() {
                    dangling[*si] += 1;
                }
            }
            if let Some(ti) = e.target_doc_id.as_ref().and_then(|t| idx.get(t)) {
                inn[*ti] += 1;
            }
        }

        let unreachable_count = docs
            .iter()
            .enumerate()
            .filter(|(i, _)| out[*i] == 0 && inn[*i] == 0)
            .count();

        to_result(&LinkGraph {
            project: sc.proj.slug.clone(),
            branch: sc.br.name.clone(),
            nodes: docs
                .iter()
                .enumerate()
                .map(|(i, d)| GraphNode {
                    id: d.id.to_string(),
                    path: d.path.clone(),
                    title: d.title.clone(),
                    out_links: out[i],
                    in_links: inn[i],
                    dangling: dangling[i],
                })
                .collect(),
            edges: edges
                .into_iter()
                .map(|e| GraphEdge {
                    source: e.source_doc_id.to_string(),
                    target: e.target_doc_id.map(|t| t.to_string()),
                    raw_target: e.raw_target.clone(),
                    link_type: e.link_type.clone(),
                    anchor: e.anchor.clone(),
                })
                .collect(),
            unreachable_count,
        })
    }

    /// Change history of one document on a branch.
    #[tool(
        name = "get_history",
        description = "List the commit history of a document on a branch, newest first, including version ids. Use a version id with read_document(version_id=...) or get_diff."
    )]
    async fn get_history(
        &self,
        Parameters(args): Parameters<HistoryArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let caller = resolved.caller;
        let sc = scope(&self.state, &args.project, args.branch.as_deref(), caller).await?;
        let snap = load_snapshot(&self.state, &sc).await?;
        let visible = visible_ids(&self.state, &sc, &snap).await?;
        let id = args
            .doc_id
            .as_deref()
            .map(|s| Uuid::parse_str(s.trim()))
            .transpose()
            .map_err(|_| McpError::invalid_params("doc_id must be a UUID", None))?;
        let doc = snap
            .find_doc(args.path.as_deref(), id)
            .filter(|d| visible.contains(&d.id))
            .map(|d| (d.id, d.path.clone()));
        // 分支上已删除的文档：历史仍在，成员可按 id / path 查到并回滚
        let (doc_id, doc_path) = match doc {
            Some(pair) => pair,
            None if sc.with_unpublished => {
                let row = if let Some(id) = id {
                    doc_write::load_doc(&self.state.db, &sc.proj, id)
                        .await
                        .map_err(err)?
                } else {
                    let p = args
                        .path
                        .as_deref()
                        .unwrap_or("")
                        .trim()
                        .trim_start_matches("./");
                    document::Entity::find()
                        .filter(document::Column::ProjectId.eq(sc.proj.id))
                        .filter(document::Column::Path.eq(p))
                        .one(&self.state.db)
                        .await
                        .map_err(crate::error::AppError::from)
                        .map_err(err)?
                        .ok_or_else(|| {
                            McpError::resource_not_found(
                                format!("no document matches in project '{}'", args.project),
                                None,
                            )
                        })?
                };
                (row.id, row.path)
            }
            None => {
                return Err(McpError::resource_not_found(
                    format!("no document matches in project '{}'", args.project),
                    None,
                ))
            }
        };

        let limit = args.limit.unwrap_or(20).clamp(1, 100);
        let offset = args.offset.unwrap_or(0).min(1000);
        let Some(head) = sc.br.head_commit_id else {
            return to_result(&HistoryResult {
                project: sc.proj.slug,
                branch: sc.br.name,
                document_id: doc_id.to_string(),
                path: doc_path,
                count: 0,
                items: vec![],
            });
        };

        let graph = vcs::CommitGraph::load(&self.state.db, sc.proj.id)
            .await
            .map_err(crate::error::AppError::from)
            .map_err(err)?;
        // 当前 head 上的版本（已删除则为 None）
        let current_vid = vcs::doc_state(&self.state.db, &graph, sc.br.head_commit_id, doc_id)
            .await
            .map_err(crate::error::AppError::from)
            .map_err(err)?
            .filter(|s| s.change_type != "deleted")
            .and_then(|s| s.version_id);
        let chain = graph.chain(head);
        let pos: HashMap<Uuid, usize> = chain.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let cds = commit_doc::Entity::find()
            .filter(commit_doc::Column::DocumentId.eq(doc_id))
            .filter(commit_doc::Column::CommitId.is_in(chain))
            .all(&self.state.db)
            .await
            .map_err(crate::error::AppError::from)
            .map_err(err)?;
        let commit_ids: Vec<Uuid> = cds.iter().map(|c| c.commit_id).collect();
        let commits = commit::Entity::find()
            .filter(commit::Column::Id.is_in(commit_ids.clone()))
            .all(&self.state.db)
            .await
            .map_err(crate::error::AppError::from)
            .map_err(err)?;
        let by_commit: HashMap<Uuid, commit::Model> =
            commits.into_iter().map(|c| (c.id, c)).collect();
        let author_ids: Vec<Uuid> = by_commit.values().map(|c| c.author_id).collect();
        let users = user::Entity::find()
            .filter(user::Column::Id.is_in(author_ids))
            .all(&self.state.db)
            .await
            .map_err(crate::error::AppError::from)
            .map_err(err)?;
        let by_user: HashMap<Uuid, user::Model> = users.into_iter().map(|u| (u.id, u)).collect();
        let ver_ids: Vec<Uuid> = cds.iter().filter_map(|c| c.version_id).collect();
        let sizes: HashMap<Uuid, i32> = if ver_ids.is_empty() {
            HashMap::new()
        } else {
            doc_version::Entity::find()
                .filter(doc_version::Column::Id.is_in(ver_ids))
                .all(&self.state.db)
                .await
                .map_err(crate::error::AppError::from)
                .map_err(err)?
                .into_iter()
                .map(|v| (v.id, v.size_bytes))
                .collect()
        };

        let mut items: Vec<(usize, HistoryItem)> = cds
            .into_iter()
            .map(|cd| {
                let idx = pos.get(&cd.commit_id).copied().unwrap_or(usize::MAX);
                let c = by_commit.get(&cd.commit_id);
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
                (
                    idx,
                    HistoryItem {
                        commit_id: cd.commit_id.to_string(),
                        message: c.map(|c| c.message.clone()).unwrap_or_default(),
                        commit_type: c.map(|c| c.commit_type.clone()).unwrap_or_default(),
                        author,
                        created_at: c.map(|c| ts(c.created_at)).unwrap_or_default(),
                        change_type: cd.change_type.clone(),
                        size_bytes: cd
                            .version_id
                            .and_then(|v| sizes.get(&v).copied())
                            .unwrap_or(0) as i64,
                        version_id: cd.version_id.map(|v| v.to_string()),
                        current: cd.version_id.is_some() && cd.version_id == current_vid,
                    },
                )
            })
            .collect();
        items.sort_by_key(|(idx, _)| *idx);
        let total = items.len();
        let page: Vec<HistoryItem> = items
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(_, item)| item)
            .collect();

        to_result(&HistoryResult {
            project: sc.proj.slug,
            branch: sc.br.name,
            document_id: doc_id.to_string(),
            path: doc_path,
            count: total,
            items: page,
        })
    }

    /// Unified diff between two versions of a document.
    #[tool(
        name = "get_diff",
        description = "Return a unified diff between two versions of a document. Defaults to the branch head vs. the version right before it; get version ids from get_history."
    )]
    async fn get_diff(
        &self,
        Parameters(args): Parameters<DiffArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let caller = resolved.caller;
        let sc = scope(&self.state, &args.project, args.branch.as_deref(), caller).await?;
        let snap = load_snapshot(&self.state, &sc).await?;
        let visible = visible_ids(&self.state, &sc, &snap).await?;
        let id = args
            .doc_id
            .as_deref()
            .map(|s| Uuid::parse_str(s.trim()))
            .transpose()
            .map_err(|_| McpError::invalid_params("doc_id must be a UUID", None))?;
        let doc = snap
            .find_doc(args.path.as_deref(), id)
            .filter(|d| visible.contains(&d.id))
            .ok_or_else(|| {
                McpError::resource_not_found(
                    format!("no document matches in project '{}'", args.project),
                    None,
                )
            })?;

        let parse_ver = |raw: Option<&str>| {
            raw.map(|s| Uuid::parse_str(s.trim()))
                .transpose()
                .map_err(|_| McpError::invalid_params("version ids must be UUIDs", None))
        };
        let to_vid = parse_ver(args.to_version.as_deref())?.or(doc.version_id);
        let Some(to_vid) = to_vid else {
            return Err(McpError::invalid_params(
                "document has no content to diff",
                None,
            ));
        };
        let from_vid = match parse_ver(args.from_version.as_deref())? {
            Some(v) => Some(v),
            None => previous_version(&self.state.db, doc.id, to_vid)
                .await
                .map_err(crate::error::AppError::from)
                .map_err(err)?,
        };

        let load_ver = |vid: Uuid| async move {
            doc_version::Entity::find_by_id(vid)
                .one(&self.state.db)
                .await
                .map_err(crate::error::AppError::from)
                .map_err(err)
                .and_then(|v| {
                    v.filter(|v| v.document_id == doc.id).ok_or_else(|| {
                        McpError::resource_not_found(
                            format!("version {vid} does not belong to this document"),
                            None,
                        )
                    })
                })
        };
        let to = load_ver(to_vid).await?;
        let from = match from_vid {
            Some(v) => Some(load_ver(v).await?),
            None => None,
        };

        let old = from.as_ref().map(|v| v.content.as_str()).unwrap_or("");
        let text = diff::unified(old, &to.content, args.context.unwrap_or(3).min(20));
        let (text, truncated) =
            heading::truncate_bytes(&text, self.state.cfg.mcp_max_content_bytes);

        to_result(&DiffResult {
            project: sc.proj.slug,
            branch: sc.br.name,
            path: doc.path.clone(),
            from_version: from.as_ref().map(|v| v.id.to_string()),
            to_version: Some(to.id.to_string()),
            from_updated_at: from.as_ref().map(|v| ts(v.created_at)),
            to_updated_at: Some(ts(to.created_at)),
            diff: text,
            truncated,
        })
    }

    /// Attachments referenced by a document (or all project attachments).
    #[tool(
        name = "list_attachments",
        description = "List attachments referenced by a document (relative images/links), with URLs and MIME types. Pass `all=true` to list every attachment in the project (requires membership)."
    )]
    async fn list_attachments(
        &self,
        Parameters(args): Parameters<AttachmentArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let caller = resolved.caller;
        let sc = scope(&self.state, &args.project, args.branch.as_deref(), caller).await?;
        let all = attachment::list_all(&self.state, sc.proj.id)
            .await
            .map_err(err)?;
        let all_set: HashSet<String> = all.iter().cloned().collect();

        let mut paths: Vec<String> = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        let want_all = args.all.unwrap_or(false) || (args.path.is_none() && args.doc_id.is_none());
        if want_all {
            if !sc.with_unpublished {
                return Err(McpError::invalid_params(
                    "listing all attachments requires project membership",
                    None,
                ));
            }
            paths = all;
        } else {
            let snap = load_snapshot(&self.state, &sc).await?;
            let visible = visible_ids(&self.state, &sc, &snap).await?;
            let id = args
                .doc_id
                .as_deref()
                .map(|s| Uuid::parse_str(s.trim()))
                .transpose()
                .map_err(|_| McpError::invalid_params("doc_id must be a UUID", None))?;
            let doc = snap
                .find_doc(args.path.as_deref(), id)
                .filter(|d| visible.contains(&d.id))
                .ok_or_else(|| {
                    McpError::resource_not_found(
                        format!("no document matches in project '{}'", args.project),
                        None,
                    )
                })?;
            let dir = doc.path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            for raw in referenced_assets(&doc.content) {
                let candidate = crate::services::links::clean_path(dir, &raw)
                    .or_else(|| crate::services::links::clean_path("", &raw));
                match candidate {
                    Some(p) if all_set.contains(&p) => paths.push(p),
                    _ => missing.push(raw),
                }
            }
        }
        paths.sort();
        paths.dedup();
        paths.truncate(500);

        let mut attachments = Vec::with_capacity(paths.len());
        for path in paths {
            attachments.push(attachment_info(&self.state, sc.proj.id, &path).await);
        }
        missing.sort();
        missing.dedup();

        to_result(&AttachmentResult {
            project: sc.proj.slug,
            branch: sc.br.name,
            count: attachments.len(),
            attachments,
            missing,
        })
    }

    /// Edit one document's content (creates a version + commit).
    #[tool(
        name = "save_document",
        description = "Edit the content of one document. Requires an API token with scope=write and the Editor role on the project. Pass `content` to replace the whole body, or `edits` (array of {old_text, new_text, replace_all?}, applied in order) for targeted changes; `old_text` must occur exactly once unless replace_all=true. Every save creates a new version + commit: visible in get_history, diffable with get_diff, reversible with revert_document. Pass `base_version_id` (from read_document) for optimistic locking: if the document changed meanwhile the call fails instead of overwriting."
    )]
    async fn save_document(
        &self,
        Parameters(args): Parameters<SaveDocumentArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let (sc, uid) = write_scope(
            &self.state,
            &args.project,
            args.branch.as_deref(),
            &resolved,
        )
        .await?;
        let doc = target_doc(
            &self.state,
            &sc,
            &args.project,
            args.path.as_deref(),
            args.doc_id.as_deref(),
        )
        .await?;
        let base = args
            .base_version_id
            .as_deref()
            .map(|s| Uuid::parse_str(s.trim()))
            .transpose()
            .map_err(|_| McpError::invalid_params("base_version_id must be a UUID", None))?;

        let (new_content, applied_edits) = match (args.content.as_deref(), args.edits.as_deref()) {
            (Some(_), Some(_)) => {
                return Err(McpError::invalid_params(
                    "provide either `content` or `edits`, not both",
                    None,
                ))
            }
            (None, None) => {
                return Err(McpError::invalid_params(
                    "provide `content` (full body) or `edits` (old_text/new_text list)",
                    None,
                ))
            }
            (Some(c), None) => (c.to_string(), None),
            (None, Some(edits)) => {
                if edits.is_empty() {
                    return Err(McpError::invalid_params("`edits` must not be empty", None));
                }
                let (text, n) = apply_edits(&doc.content, edits)?;
                (text, Some(n))
            }
        };

        let out = doc_write::save(
            &self.state,
            &sc.proj,
            &sc.br,
            doc.id,
            uid,
            &new_content,
            args.message.as_deref(),
            base,
        )
        .await
        .map_err(err)?;

        to_result(&serde_json::json!({
            "project": sc.proj.slug,
            "branch": sc.br.name,
            "id": doc.id.to_string(),
            "path": doc.path,
            "url": doc_url(&self.state, &sc.proj.slug, &doc.path, sc.with_unpublished),
            "version_id": out.version_id.map(|v| v.to_string()),
            "commit_id": out.commit_id.map(|v| v.to_string()),
            "updated_at": out.updated_at.map(ts),
            "unchanged": out.unchanged,
            "applied_edits": applied_edits,
            "total_lines": heading::line_count(&new_content).max(1),
            "total_bytes": new_content.len(),
        }))
    }

    /// Create a new document.
    #[tool(
        name = "create_document",
        description = "Create a new Markdown document at `path` with the given `content`. Requires an API token with scope=write and the Editor role on the project. Fails if another live document already uses that path or file name. The creation is a commit, so it shows up in get_history."
    )]
    async fn create_document(
        &self,
        Parameters(args): Parameters<CreateDocumentArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let (sc, uid) = write_scope(
            &self.state,
            &args.project,
            args.branch.as_deref(),
            &resolved,
        )
        .await?;
        let out = doc_write::create(
            &self.state,
            &sc.proj,
            &sc.br,
            &args.path,
            &args.content,
            uid,
            args.message.as_deref(),
        )
        .await
        .map_err(err)?;

        to_result(&serde_json::json!({
            "project": sc.proj.slug,
            "branch": sc.br.name,
            "id": out.doc_id.to_string(),
            "path": out.path,
            "title": out.title,
            "version_id": out.version_id.to_string(),
            "commit_id": out.commit_id.to_string(),
            "url": doc_url(&self.state, &sc.proj.slug, &out.path, sc.with_unpublished),
        }))
    }

    /// Move / rename a document.
    #[tool(
        name = "move_document",
        description = "Move or rename a document to `new_path`. Requires an API token with scope=write and the Editor role. The old path stays resolvable as an alias and the content keeps its history; relative attachments are relocated along with the document."
    )]
    async fn move_document(
        &self,
        Parameters(args): Parameters<MoveDocumentArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let (sc, uid) = write_scope(
            &self.state,
            &args.project,
            args.branch.as_deref(),
            &resolved,
        )
        .await?;
        let doc = target_doc(
            &self.state,
            &sc,
            &args.project,
            args.path.as_deref(),
            args.doc_id.as_deref(),
        )
        .await?;
        let out = doc_write::move_doc(
            &self.state,
            &sc.proj,
            &sc.br,
            doc.id,
            &args.new_path,
            uid,
            args.message.as_deref(),
        )
        .await
        .map_err(err)?;

        to_result(&serde_json::json!({
            "project": sc.proj.slug,
            "branch": sc.br.name,
            "id": doc.id.to_string(),
            "old_path": doc.path,
            "path": out.path,
            "commit_id": out.commit_id.map(|v| v.to_string()),
            "unchanged": out.unchanged,
            "assets": out.assets,
            "url": doc_url(&self.state, &sc.proj.slug, &out.path, sc.with_unpublished),
        }))
    }

    /// Delete a document (history is kept, so it can be restored).
    #[tool(
        name = "delete_document",
        description = "Delete a document from the branch (`delete` commit). Requires an API token with scope=write and the Editor role. History is kept: list revisions with get_history and restore one with revert_document (pass its doc_id/path)."
    )]
    async fn delete_document(
        &self,
        Parameters(args): Parameters<DeleteDocumentArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let (sc, uid) = write_scope(
            &self.state,
            &args.project,
            args.branch.as_deref(),
            &resolved,
        )
        .await?;
        let doc = target_doc(
            &self.state,
            &sc,
            &args.project,
            args.path.as_deref(),
            args.doc_id.as_deref(),
        )
        .await?;
        let out = doc_write::delete(
            &self.state,
            &sc.proj,
            &sc.br,
            doc.id,
            uid,
            args.message.as_deref(),
        )
        .await
        .map_err(err)?;

        to_result(&serde_json::json!({
            "project": sc.proj.slug,
            "branch": sc.br.name,
            "id": doc.id.to_string(),
            "path": out.path,
            "commit_id": out.commit_id.to_string(),
            "deleted": true,
        }))
    }

    /// Roll a document back to a previous commit / version.
    #[tool(
        name = "revert_document",
        description = "Roll a document back to the content of an earlier revision. Requires an API token with scope=write and the Editor role. Pass `commit_id` or `version_id` from get_history (or a version id from read_document). Creates a new `revert` commit instead of rewriting history, so the rollback itself is reversible too. Also restores documents that were deleted."
    )]
    async fn revert_document(
        &self,
        Parameters(args): Parameters<RevertDocumentArgs>,
        Extension(resolved): Extension<ResolvedCaller>,
    ) -> Result<CallToolResult, McpError> {
        let (sc, uid) = write_scope(
            &self.state,
            &args.project,
            args.branch.as_deref(),
            &resolved,
        )
        .await?;

        // 回滚允许恢复已删除（但仍在历史里）的文档，所以快照里找不到时回退到 documents 表
        let (doc_id, doc_path) = match target_doc(
            &self.state,
            &sc,
            &args.project,
            args.path.as_deref(),
            args.doc_id.as_deref(),
        )
        .await
        {
            Ok(d) => (d.id, d.path),
            Err(first_err) => {
                let row = if let Some(raw) = args.doc_id.as_deref() {
                    let id = Uuid::parse_str(raw.trim())
                        .map_err(|_| McpError::invalid_params("doc_id must be a UUID", None))?;
                    doc_write::load_doc(&self.state.db, &sc.proj, id)
                        .await
                        .map_err(err)?
                } else if let Some(p) = args.path.as_deref() {
                    let p = p.trim().trim_start_matches("./");
                    document::Entity::find()
                        .filter(document::Column::ProjectId.eq(sc.proj.id))
                        .filter(document::Column::Path.eq(p))
                        .one(&self.state.db)
                        .await
                        .map_err(crate::error::AppError::from)
                        .map_err(err)?
                        .ok_or(first_err)?
                } else {
                    return Err(first_err);
                };
                (row.id, row.path)
            }
        };

        let commit_id = args
            .commit_id
            .as_deref()
            .map(|s| Uuid::parse_str(s.trim()))
            .transpose()
            .map_err(|_| McpError::invalid_params("commit_id must be a UUID", None))?;
        let version_id = args
            .version_id
            .as_deref()
            .map(|s| Uuid::parse_str(s.trim()))
            .transpose()
            .map_err(|_| McpError::invalid_params("version_id must be a UUID", None))?;
        let source = match (commit_id, version_id) {
            (Some(c), None) => c,
            (None, Some(v)) => v,
            (Some(_), Some(_)) => {
                return Err(McpError::invalid_params(
                    "provide either `commit_id` or `version_id`, not both",
                    None,
                ))
            }
            (None, None) => {
                return Err(McpError::invalid_params(
                    "provide `commit_id` or `version_id` (see get_history)",
                    None,
                ))
            }
        };

        let restored = if let Some(cid) = commit_id {
            doc_write::content_at_commit(&self.state.db, doc_id, cid)
                .await
                .map_err(err)?
                .ok_or_else(|| {
                    McpError::invalid_params(
                        "revision not found for this document, or it was a deletion commit (use the commit before it)",
                        None,
                    )
                })?
        } else {
            doc_write::content_at_version(&self.state.db, doc_id, source)
                .await
                .map_err(err)?
                .ok_or_else(|| {
                    McpError::invalid_params(
                        format!("version {source} does not belong to this document"),
                        None,
                    )
                })?
        };

        let out = doc_write::revert(
            &self.state,
            &sc.proj,
            &sc.br,
            doc_id,
            uid,
            &restored,
            Some(source),
            args.message.as_deref(),
        )
        .await
        .map_err(err)?;

        to_result(&serde_json::json!({
            "project": sc.proj.slug,
            "branch": sc.br.name,
            "id": doc_id.to_string(),
            "path": doc_path,
            "url": doc_url(&self.state, &sc.proj.slug, &doc_path, sc.with_unpublished),
            "version_id": out.version_id.map(|v| v.to_string()),
            "commit_id": out.commit_id.map(|v| v.to_string()),
            "restored_from": source.to_string(),
            "unchanged": out.unchanged,
        }))
    }
}

/// `#[tool_handler]` fills in `get_info` / `list_tools` / `call_tool`.
#[tool_handler(
    name = "mdocs",
    instructions = "Read and write Markdown documentation. Start with `list_projects`, then `list_documents` to see the index, `search_documents` to find relevant material, `get_document_outline` + `read_document(section=...)` to read only the relevant part, and `get_link_graph` to explore how documents reference each other. Search hits and documents carry `url` + `anchor`; cite them in answers. Without credentials only public projects and published documents are visible; send an API token (Settings → API token) as `Authorization: Bearer <token>` to also reach the projects you are a member of, including their unpublished documents. Writing (`save_document`, `create_document`, `move_document`, `delete_document`, `revert_document`) additionally requires a token with `scope=write` and the Editor role; every write creates a new version + commit, so `get_history` shows what changed, `get_diff` compares versions and `revert_document` rolls back."
)]
impl rmcp::ServerHandler for DocsServer {
    /// 统一入口：先鉴权并把结果放进请求扩展，再交给工具路由；无论成功失败都留审计。
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let tool = request.name.to_string();
        let project = audit_project(&request.arguments);
        let detail = audit_detail(&request.arguments);

        let resolved = {
            let Some(parts) = context.extensions.get::<Parts>() else {
                return Err(McpError::internal_error("missing request context", None));
            };
            match caller(&self.state, parts).await {
                Ok((caller, info)) => ResolvedCaller { caller, info },
                Err(e) => {
                    let audit = ToolAudit::new(
                        &self.state,
                        CallerInfo {
                            user_id: None,
                            token_prefix: None,
                            client_ip: client_ip(parts),
                            token_scope: None,
                        },
                        tool,
                        project,
                        detail,
                    );
                    audit.finish::<CallToolResponse>(&Err(e.clone()));
                    return Err(e);
                }
            }
        };

        context.extensions.insert(resolved.clone());
        let audit = ToolAudit::new(&self.state, resolved.info.clone(), tool, project, detail);
        let out = self
            .tool_router
            .call(ToolCallContext::new(self, request, context))
            .await;
        audit.finish(&out);
        out
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let Some(parts) = parts_of(&context) else {
            return Ok(ListResourcesResult::with_all_items(vec![]));
        };
        let mut audit = ToolAudit::new(
            &self.state,
            CallerInfo {
                user_id: None,
                token_prefix: None,
                client_ip: client_ip(parts),
                token_scope: None,
            },
            "list_resources",
            None,
            None,
        );
        let out = async {
            let (caller, info) = caller(&self.state, parts).await?;
            audit.set_info(&info);

            let mut out = Vec::new();
            for p in visible_projects(&self.state, caller)
                .await?
                .into_iter()
                .take(10)
            {
                let Some(bid) = p.default_branch_id else {
                    continue;
                };
                let Some(br) = branch::Entity::find_by_id(bid)
                    .one(&self.state.db)
                    .await
                    .map_err(crate::error::AppError::from)
                    .map_err(err)?
                else {
                    continue;
                };
                let can_read_all = match caller {
                    Caller::Anon => false,
                    Caller::User(uid) => {
                        perm::project_role(&self.state.db, &p, uid)
                            .await
                            .map_err(err)?
                            >= ProjectRole::Reader
                    }
                };
                let snap = snapshot::load(&self.state, p.id, br.id, br.head_commit_id)
                    .await
                    .map_err(err)?;
                let published = if can_read_all {
                    None
                } else {
                    Some(
                        snapshot::published_ids(&self.state, p.id)
                            .await
                            .map_err(err)?,
                    )
                };
                for d in snap
                    .docs
                    .iter()
                    .filter(|d| published.as_ref().is_none_or(|ids| ids.contains(&d.id)))
                    .take(100)
                {
                    out.push(
                        Resource::new(
                            format!("mdocs://{}/{}", p.slug, encode_path(&d.path)),
                            d.path.clone(),
                        )
                        .with_title(d.title.clone())
                        .with_description(format!("{} · {}", p.slug, d.path))
                        .with_mime_type("text/markdown")
                        .with_size(d.size_bytes.max(0) as u64),
                    );
                }
                if out.len() >= 500 {
                    break;
                }
            }
            Ok(ListResourcesResult::with_all_items(out))
        }
        .await;
        audit.finish(&out);
        out
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        Ok(ListResourceTemplatesResult::with_all_items(
            vec![ResourceTemplate::new(
                "mdocs://{project}/{path}",
                "document",
            )
            .with_title("Markdown document")
            .with_description(
                "Read a document by project slug and path, e.g. mdocs://handbook/guide/install.md",
            )
            .with_mime_type("text/markdown")],
        ))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let Some(parts) = parts_of(&context) else {
            return Err(McpError::invalid_request("missing request context", None));
        };
        let project = request
            .uri
            .strip_prefix("mdocs://")
            .and_then(|rest| rest.split_once('/'))
            .map(|(slug, _)| slug.to_string());
        let mut audit = ToolAudit::new(
            &self.state,
            CallerInfo {
                user_id: None,
                token_prefix: None,
                client_ip: client_ip(parts),
                token_scope: None,
            },
            "read_resource",
            project,
            Some(request.uri.clone()),
        );
        let out = async {
            let (caller, info) = caller(&self.state, parts).await?;
            audit.set_info(&info);

            let rest = request
                .uri
                .strip_prefix("mdocs://")
                .ok_or_else(|| McpError::invalid_params("uri must start with mdocs://", None))?;
            let (slug, raw_path) = rest.split_once('/').ok_or_else(|| {
                McpError::invalid_params("uri must be mdocs://{project}/{path}", None)
            })?;
            let path = decode_path(raw_path);

            let sc = scope(&self.state, slug, None, caller).await?;
            let snap = load_snapshot(&self.state, &sc).await?;
            let visible = visible_ids(&self.state, &sc, &snap).await?;
            let doc = snap
                .find_doc(Some(&path), None)
                .filter(|d| visible.contains(&d.id))
                .ok_or_else(|| {
                    McpError::resource_not_found(
                        format!("no document '{}' in project '{}'", path, slug),
                        None,
                    )
                })?;

            Ok(ReadResourceResponse::Complete(ReadResourceResult::new(
                vec![ResourceContents::text(doc.content.clone(), request.uri)
                    .with_mime_type("text/markdown")],
            )))
        }
        .await;
        audit.finish(&out);
        out
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        Ok(ListPromptsResult::with_all_items(vec![Prompt::new(
            "answer_with_citations",
            Some("Answer a question from an MDocs project, citing documents and anchors."),
            Some(vec![
                PromptArgument::new("project")
                    .with_description("Project slug (see list_projects)")
                    .with_required(true),
                PromptArgument::new("question")
                    .with_description("The question to answer")
                    .with_required(true),
            ]),
        )]))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        if request.name != "answer_with_citations" {
            return Err(McpError::invalid_params(
                format!("unknown prompt '{}'", request.name),
                None,
            ));
        }
        let args = request.arguments.unwrap_or_default();
        let project = args
            .get("project")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let question = args
            .get("question")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if project.is_empty() || question.is_empty() {
            return Err(McpError::invalid_params(
                "prompt requires `project` and `question`",
                None,
            ));
        }

        let text = format!(
            "You are answering questions from the MDocs knowledge base.\n\
             Project: {project}\n\
             Question: {question}\n\n\
             Follow these steps:\n\
             1. Call `search_documents` with project=\"{project}\" and a short keyword query.\n\
             2. For each promising hit, call `get_document_outline`, then `read_document(section=...)` \
                (or `offset`/`limit`) to read only the relevant part. Do not dump whole long documents.\n\
             3. Answer only from the documents you actually read. If the knowledge base does not \
                contain the answer, say so explicitly instead of guessing.\n\
             4. Cite every claim with the document title, its `path` and its `url` (append `#anchor` \
                when the hit or section has an anchor).\n\
             5. Quote short snippets when the wording matters; keep the final answer concise."
        );

        Ok(GetPromptResponse::Complete(
            rmcp::model::GetPromptResult::new(vec![PromptMessage::new_text(Role::User, text)]),
        ))
    }
}

/// 当前调用者可见的全部项目（公开 + 成员）。
async fn visible_projects(
    state: &AppState,
    caller: Caller,
) -> Result<Vec<project::Model>, McpError> {
    let mut visible = sea_orm::Condition::any().add(project::Column::Visibility.eq("public"));
    if let Caller::User(uid) = caller {
        let member_of: Vec<Uuid> = project_member::Entity::find()
            .filter(project_member::Column::UserId.eq(uid))
            .all(&state.db)
            .await
            .map_err(err)?
            .into_iter()
            .map(|m| m.project_id)
            .collect();
        visible = visible.add(project::Column::OwnerId.eq(uid));
        if !member_of.is_empty() {
            visible = visible.add(project::Column::Id.is_in(member_of));
        }
    }
    Ok(project::Entity::find()
        .filter(visible)
        .order_by_desc(project::Column::UpdatedAt)
        .all(&state.db)
        .await
        .map_err(crate::error::AppError::from)
        .map_err(err)?)
}

/// Build the Streamable HTTP service mounted at `/mcp`.
pub fn service(
    state: AppState,
) -> rmcp::transport::streamable_http_server::StreamableHttpService<
    DocsServer,
    rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
> {
    use rmcp::transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    };
    let mut cfg = StreamableHttpServerConfig::default();
    cfg.allowed_hosts = state.cfg.mcp_allowed_hosts();
    StreamableHttpService::new(
        move || Ok(DocsServer::new(state.clone())),
        std::sync::Arc::new(LocalSessionManager::default()),
        cfg,
    )
}
