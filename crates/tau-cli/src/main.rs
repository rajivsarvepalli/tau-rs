//! The stock `tau` binary: Tau with its built-in extensions.

fn main() -> std::process::ExitCode {
    tau_cli::main_with(tau_cli::builtin_extensions())
}
