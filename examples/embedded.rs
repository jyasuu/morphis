//! Embed Morphis in your own service: build the schema in-process and
//! execute a query without running the server binary.
//! Run: cargo run --example embedded   (no database needed for introspection)
use std::sync::Arc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Arc::new(morphis::Config::from_file("config.yaml")?);
    let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy(&config.database.url)?;
    let schema = morphis::schema::build_schema(config.clone(), pool).await;
    let resp = morphis::schema::execute_guarded(
        &schema,
        async_graphql::Request::new("{ __schema { queryType { name } } }"),
        morphis::schema::Identity::default(),
        &config,
        "example",
    )
    .await;
    println!(
        "ok={} data={}",
        resp.is_ok(),
        serde_json::to_value(&resp.data)?
    );
    Ok(())
}
