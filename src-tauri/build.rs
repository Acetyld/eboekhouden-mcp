fn main() {
    // Tauri's build step (icons, capabilities, the app's config) only for the menu-bar app.
    #[cfg(feature = "app")]
    tauri_build::build()
}
