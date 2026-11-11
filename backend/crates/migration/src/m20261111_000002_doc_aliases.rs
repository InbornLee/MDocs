//! 文档旧路径别名：改名 / 移动后，旧路径被记录下来用于解析老链接和
//! 旧书签，避免必须改写所有引用它的文档。

use sea_orm_migration::prelude::*;

#[derive(DeriveIden)]
enum DocAliases {
    Table,
    Id,
    ProjectId,
    DocumentId,
    Path,
    CreatedAt,
}

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(DocAliases::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(DocAliases::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(DocAliases::ProjectId).uuid().not_null())
                    .col(ColumnDef::new(DocAliases::DocumentId).uuid().not_null())
                    .col(ColumnDef::new(DocAliases::Path).string_len(512).not_null())
                    .col(
                        ColumnDef::new(DocAliases::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx-doc-aliases-unique")
                    .table(DocAliases::Table)
                    .col(DocAliases::ProjectId)
                    .col(DocAliases::Path)
                    .unique()
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx-doc-aliases-doc")
                    .table(DocAliases::Table)
                    .col(DocAliases::ProjectId)
                    .col(DocAliases::DocumentId)
                    .to_owned(),
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(DocAliases::Table).to_owned())
            .await
    }
}
