const NOTICE: &str = "iron-suite was renamed to iron-stack.\n\n    cargo install iron-stack\n\nThe binary is still called iron. Project: https://github.com/arielonoriaga/iron-stack";

fn main() {
    eprintln!("{NOTICE}");
    std::process::exit(1);
}
