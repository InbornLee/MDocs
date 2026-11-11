use sea_orm::entity::prelude::*;

/// 显式创建的目录（含空目录）。有文档的目录不需要在这里有记录，
/// 树渲染时由文档路径推导；本表只负责让空目录也能保留下来。
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_dirs")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub project_id: Uuid,
    /// 相对项目根的目录路径，不带结尾斜杠，如 `docs/arch`
    pub path: String,
    pub created_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
