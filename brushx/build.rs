//! Embeds the Windows icon for the `brushx` wrapper executable.

fn main() -> Result<(), embed_resource::CompilationResult> {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo::rerun-if-changed=resources/brushx.rc");
        println!("cargo::rerun-if-changed=resources/brushx.ico");
        embed_resource::compile_for("resources/brushx.rc", ["brushx"], embed_resource::NONE)
            .manifest_required()?;
    }
    Ok(())
}
