//! Compiles the window's Slint markup into Rust.

fn main() {
    slint_build::compile("ui/settings.slint").expect("compiling ui/settings.slint");
}
