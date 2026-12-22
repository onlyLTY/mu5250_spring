use slint_build::{CompilerConfiguration, EmbedResourcesKind};

fn main() {
    // Nested components and conditional font sizes are not all discovered by Slint 1.13.
    std::env::set_var("SLINT_FONT_SIZES", "12,13,14,16,18,22,30,38");
    let config =
        CompilerConfiguration::new().embed_resources(EmbedResourcesKind::EmbedForSoftwareRenderer);
    slint_build::compile_with_config("ui/main.slint", config).expect("编译 MU5250 小屏页面失败");
}
