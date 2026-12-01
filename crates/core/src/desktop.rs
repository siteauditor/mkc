//! mkc's desktop entry on Linux, which `mkc install --user` writes for the user and the
//! packages install for everyone.

/// mkc's app ID, which names its desktop entry, its icon and its AppStream metadata, and which
/// xdg-desktop-portal knows it by.
pub const APP_ID: &str = "io.github.siteauditor.mkc";

/// The entry's text, running `exec`, already quoted for an `Exec` line: in the app menu, it
/// opens the settings window.
pub fn entry(exec: &str) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=mkc\n\
         GenericName=Mouse and keyboard sharing\n\
         Comment=Share one mouse, keyboard and clipboard across machines\n\
         Exec={exec} settings\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         StartupWMClass={APP_ID}\n\
         Keywords=mouse;keyboard;clipboard;kvm;share;\n\
         Categories=Utility;\n"
    )
}
