use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    session_store::init_tracing();
    match session_store::run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(code = err.code(), error = %err, "session-store failed to start");
            ExitCode::from(1)
        }
    }
}
