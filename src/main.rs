#[tokio::main]
async fn main() {
    if let Err(e) = rumi::run().await {
        eprintln!("rumi: {e}");
        std::process::exit(1);
    }
}
