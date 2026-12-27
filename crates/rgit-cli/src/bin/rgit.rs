#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    #[cfg(unix)]
    rgit_cli::initialize_umask();
    rgit_cli::run_cli()
}
