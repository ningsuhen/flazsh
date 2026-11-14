#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    flazsh_harness::soak::run().await
}
