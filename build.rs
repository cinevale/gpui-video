//! Links libass (subtitles) through pkg-config, so its location comes from the system (Debian's libass-dev,
//! Homebrew's libass) instead of a hard-coded path.

fn main() {
    if let Err(e) = pkg_config::Config::new()
        .atleast_version("0.17")
        .probe("libass")
    {
        // A build script's way to fail with a message: the build stops here, saying what to install.
        println!(
            "cargo::error=libass 0.17 or newer wasn't found through pkg-config ({e}); install libass-dev"
        );
    }
}
