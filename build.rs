fn main() {
    // Fonts and textures go into the program itself, so it runs from anywhere.
    let config = slint_build::CompilerConfiguration::new().embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("ui/app.slint", config).expect("failed to compile ui/app.slint");
}
