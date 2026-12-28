#[cfg(unix)]
fn main() -> std::process::ExitCode {
    ac_bench::main()
}

#[cfg(not(unix))]
fn main() {
    eprintln!("ac-bench only runs on Linux");
    std::process::exit(1);
}
