use std::time::Duration;

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("version") => println!("{}", env!("FAKE_OHI_VERSION")),
        // Stands in for a long-running on-host integration.
        _ => loop {
            std::thread::sleep(Duration::from_secs(60));
        },
    }
}
