use slint_build::{CompilerConfiguration, EmbedResourcesKind};

fn main() {
    let config =
        CompilerConfiguration::new().embed_resources(EmbedResourcesKind::EmbedForSoftwareRenderer);
    slint_build::compile_with_config("ui/main.slint", config).expect("编译 MU5250 小屏页面失败");
}
