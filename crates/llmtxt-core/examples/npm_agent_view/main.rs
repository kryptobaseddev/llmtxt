//! Read the installed npm documentation as plain data, without invoking npm.
mod measure;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = std::env::args_os()
        .nth(1)
        .map(|dir| std::path::PathBuf::from(dir).join(measure::CONFIG))
        .or_else(measure::installed)
        .ok_or("pass the npm docs directory containing content/using-npm/config.md")?;
    let report = measure::benchmark(&std::fs::read_to_string(file)?)?;
    print!("{report}");
    Ok(())
}
