//! 显式目录：文档树里的目录原本由文档路径推导，空目录无处存放。
//! 这张表只记录「用户显式创建 / 保留」的目录，树渲染时与文档推导出的
//! 目录合并；有文档的目录即使没有记录也照常出现。

use sea_orm_migration::prelude::*;

#[derive(DeriveIden)]
enum ProjectDirs {
    Table,
    Id,
    ProjectId,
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
                    .table(ProjectDirs::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(ProjectDirs::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(ProjectDirs::ProjectId).uuid().not_null())
                    .col(
                        ColumnDef::new(ProjectDirs::Path)
                            .string_len(512)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(ProjectDirs::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx-project-dirs-unique")
                    .table(ProjectDirs::Table)
                    .col(ProjectDirs::ProjectId)
                    .col(ProjectDirs::Path)
                    .unique()
                    .to_owned(),
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(ProjectDirs::Table).to_owned())
            .await
    }
}
