//! Keep the beta visible in About, logs and Windows dump file versions.
//! Package filenames and updater comparisons still use the workspace version.
pub const BETA: u16 = 7; // Set to zero for a stable release.

pub fn label() -> String {
    let version = env!("CARGO_PKG_VERSION");
    if BETA == 0 {
        version.to_owned()
    } else {
        format!("{version}-beta.{BETA}")
    }
}

pub fn file_version() -> (u16, u16, u16, u16) {
    let component = |text: &str| text.parse::<u16>().expect("Windows version component");
    (
        component(env!("CARGO_PKG_VERSION_MAJOR")),
        component(env!("CARGO_PKG_VERSION_MINOR")),
        component(env!("CARGO_PKG_VERSION_PATCH")),
        BETA,
    )
}
