//! Cargo does not see a new file in `migrations/` by itself, so a build could
//! leave it out of the binary.

fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
