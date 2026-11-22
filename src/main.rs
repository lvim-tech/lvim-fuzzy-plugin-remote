//! The stand-alone program of the plugin (`lvim-fuzzy-plugin install` builds it); lfz and lvc carry the same code.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("xfer") {
        std::process::exit(lvim_fuzzy_plugin_remote::xfer(&args[1..]));
    }
    lvim_fuzzy_plugin_remote::run();
}
