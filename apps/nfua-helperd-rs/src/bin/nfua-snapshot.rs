//! `nfua-snapshot`: system snapshots around package changes and starts (NFUA OS).

fn main() {
    std::process::exit(nfua_helperd_rs::snapshot_modes::cli(std::env::args().skip(1).collect()));
}
