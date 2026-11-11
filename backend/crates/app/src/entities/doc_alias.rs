use sea_orm::entity::prelude::*;

/// 文档的旧路径（改名 / 移动前的位置）。解析链接时在真实路径之后回退到
/// 这些别名，旧链接和旧书签因此仍然有效。
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "doc_aliases")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub project_id: Uuid,
    pub document_id: Uuid,
    /// 历史路径（含 .md 扩展名，相对项目根）
    pub path: String,
    pub created_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
