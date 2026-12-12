fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            // A dock renders the terminal and SFTP together on the Windows UI thread.
            println!("cargo:rustc-link-arg=/STACK:8388608");
        }
        println!("cargo:rerun-if-changed=relay.rc");
        println!("cargo:rerun-if-changed=assets/relay.ico");
        embed_resource::compile("relay.rc", embed_resource::NONE)
            .manifest_required()
            .expect("embed Relay's Windows icon");
    }
}
