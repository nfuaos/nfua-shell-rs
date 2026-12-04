fn main() {
    let args = nfua_recorder_rs::lossy_args(std::env::args_os().skip(1));
    std::process::exit(nfua_recorder_rs::run_entry(&args));
}
