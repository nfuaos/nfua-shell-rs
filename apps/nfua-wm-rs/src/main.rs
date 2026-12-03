fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(nfua_wm_rs::run(&args));
}
