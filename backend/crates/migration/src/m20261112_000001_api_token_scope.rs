//! API token 权限范围：`read` 只读（默认）/ `write` 可写。
//!
//! 新增列默认 `read`：迁移前创建的 token 一律降级为只读，
//! 需要 MCP 写工具（编辑 / 新建 / 移动 / 删除 / 回滚）时重新生成 write token。

use sea_orm_migration::prelude::*;

#[derive(DeriveIden)]
enum ApiTokens {
    Table,
    Scope,
}

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(ApiTokens::Table)
                    .add_column(
                        ColumnDef::new(ApiTokens::Scope)
                            .string_len(16)
                            .not_null()
                            .default("read"),
                    )
                    .to_owned(),
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(ApiTokens::Table)
                    .drop_column(ApiTokens::Scope)
                    .to_owned(),
            )
            .await?;
        Ok(())
    }
}
