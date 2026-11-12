fn build_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
}

fn main() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_supports_scheduler_blocking_poll() {
        let runtime = build_runtime().unwrap();
        runtime.block_on(async {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                });
            });
        });
    }
}
