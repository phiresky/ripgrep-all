use anyhow::Context;

use std::process::Command;

// TODO: add --rg-params=..., --rg-preview-params=... and --fzf-params=... params
// TODO: remove passthrough_args
fn main() -> anyhow::Result<()> {
    env_logger::init();
    let mut args = std::env::args().skip(1);
    let query = args.next().context("no query")?;
    let fname = match args.next() {
        None if query == "-h" || query == "--help" => {
            println!(
                "Usage: rga-fzf-open <QUERY> <FILE>\n\nOpen the selected file. For PDFs, use QUERY to search within the file when Evince is available."
            );
            return Ok(());
        }
        fname => fname.context("no filename")?,
    };
    // let instance_id = std::env::var("RGA_FZF_INSTANCE").unwrap_or("unk".to_string());

    if fname.ends_with(".pdf") {
        use std::io::ErrorKind::*;

        let worked = Command::new("evince")
            .arg("--find")
            .arg(&query)
            .arg(&fname)
            .spawn()
            .map_or_else(
                |err| match err.kind() {
                    NotFound => Ok(false),
                    _ => Err(err),
                },
                |_| Ok(true),
            )?;
        if worked {
            return Ok(());
        }
    }
    Ok(open::that_detached(&fname)?)
}
