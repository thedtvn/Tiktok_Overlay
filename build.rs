// Embeds the app icon and version info into ttoverlay.exe on Windows. GPUI loads icon
// resource 1 for its windows, so the taskbar, title bar and Explorer all show it.
fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_WINDOWS").is_err() {
        return;
    }
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|p| p.parse::<u16>().unwrap_or(0))
        .chain(std::iter::repeat(0));
    let (a, b, c) = (
        parts.next().unwrap(),
        parts.next().unwrap(),
        parts.next().unwrap(),
    );
    let numeric = format!("VERSION_NUMERIC={a},{b},{c},0");
    let text = format!("VERSION_TEXT=\"{version}\"");
    embed_resource::compile("assets/app.rc", [numeric.as_str(), text.as_str()])
        .manifest_optional()
        .unwrap();
}
