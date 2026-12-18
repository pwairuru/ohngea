//! Fresh-server telephony bootstrap — the out-of-the-box call path.
//! Regression: a bootstrapped tenant must get per-domain dialplans whose
//! bridges point at it, and the seeded `default`-domain bridges must be
//! repointed (the Sofia profile hunts the single `default` context).
//! Without both, every call 404s NO_ROUTE_DESTINATION.

use pbx_db::entities::{dialplan_details, dialplans, domains};
use pbx_db::seeds::{repoint_default_bridges, seed_on_boot, DIALPLAN_SEED};
use pbx_db::{connect_sqlite_memory, create_schema};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use uuid::Uuid;

async fn mem_db() -> sea_orm::DatabaseConnection {
    let db = connect_sqlite_memory().await.unwrap();
    create_schema(&db).await.unwrap();
    db
}

#[tokio::test]
async fn bootstrap_seeds_tenant_dialplans_and_repoints_default_bridges() {
    let db = mem_db().await;
    let default_id = Uuid::now_v7();
    let tenant_id = Uuid::now_v7();

    // Migrator-equivalent boot seed for the placeholder `default` domain.
    seed_on_boot(&db, default_id, "default").await.unwrap();
    // First-tenant bootstrap seed.
    seed_on_boot(&db, tenant_id, "acme.example").await.unwrap();

    // Tenant got its own dialplan set with bridges rewritten to it.
    let tenant_dps = dialplans::Entity::find()
        .filter(dialplans::Column::DomainId.eq(tenant_id))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(
        tenant_dps.len(),
        DIALPLAN_SEED.len(),
        "tenant must get the full dialplan seed set"
    );
    let tenant_dp_ids: Vec<Uuid> = tenant_dps.iter().map(|r| r.dialplan_uuid).collect();
    let tenant_bridges = dialplan_details::Entity::find()
        .filter(dialplan_details::Column::DialplanUuid.is_in(tenant_dp_ids))
        .filter(dialplan_details::Column::Data.contains("@acme.example"))
        .all(&db)
        .await
        .unwrap();
    assert!(
        !tenant_bridges.is_empty(),
        "tenant bridges must point at the tenant domain"
    );

    // Repoint the seeded default-domain bridges at the tenant.
    let n = repoint_default_bridges(&db, "acme.example").await.unwrap();
    assert!(n > 0, "expected default bridges to repoint");
    let stale = dialplan_details::Entity::find()
        .filter(dialplan_details::Column::Data.contains("@default"))
        .all(&db)
        .await
        .unwrap();
    assert!(
        stale.is_empty(),
        "no bridge may still point at @default: {:?}",
        stale.iter().map(|r| &r.data).collect::<Vec<_>>()
    );

    // Idempotent + no-op for the placeholder domain itself.
    assert_eq!(
        repoint_default_bridges(&db, "acme.example").await.unwrap(),
        0
    );
    assert_eq!(repoint_default_bridges(&db, "default").await.unwrap(), 0);

    // Domains rows exist for both tenants (FK parents intact).
    assert!(domains::Entity::find_by_id(default_id)
        .one(&db)
        .await
        .unwrap()
        .is_some());
    assert!(domains::Entity::find_by_id(tenant_id)
        .one(&db)
        .await
        .unwrap()
        .is_some());
}
