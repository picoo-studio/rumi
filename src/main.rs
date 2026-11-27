fn build_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
}

fn main() {
    rumi::init_rustls_crypto_provider();
    let runtime = match build_runtime() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("rumi: {e}");
            std::process::exit(1);
        }
    };

    if let Err(e) = runtime.block_on(rumi::run()) {
        eprintln!("rumi: {e}");
        std::process::exit(1);
    }
}
