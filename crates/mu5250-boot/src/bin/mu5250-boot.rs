use anyhow::{bail, Result};
use mu5250_boot::{decide::decide, launch::launch, BootPaths};

#[cfg(all(target_os = "linux", target_env = "musl"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<()> {
    const HELP: &str = "mu5250-boot decide-boot [--dry-run] | launch";
    let paths = BootPaths::default();
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["decide-boot"] | ["decide-boot", "--dry-run"] => {
            let decision = decide(&paths, args.len() == 2)?;
            println!("{} {}", decision.mode, decision.reason);
        }
        ["launch"] => launch(&paths)?,
        ["--help" | "-h"] => println!("{HELP}"),
        _ => bail!("{HELP}"),
    }
    Ok(())
}
