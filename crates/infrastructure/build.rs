fn main() {
    // SQLx embeds the directory at compile time. Track additions as well as edits.
    println!("cargo:rerun-if-changed=../../migrations");
    println!("cargo:rerun-if-changed=fixtures/legacy");
}
