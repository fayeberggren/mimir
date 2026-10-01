#[tokio::main]
async fn main() -> anyhow::Result<()> {
    mimir::run().await
}
