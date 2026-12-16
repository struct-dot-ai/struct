// `sqlx::migrate!` reads migrations/ when the crate compiles; rebuild when a file there changes.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
