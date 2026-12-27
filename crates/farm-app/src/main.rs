//! farm binary: the whole CLI lives in `farm_app::run`.

fn main() {
    if let Err(err) = farm_app::run() {
        eprintln!("farm: {err:#}");
        std::process::exit(2);
    }
}
