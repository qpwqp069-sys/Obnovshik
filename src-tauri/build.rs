fn main() {
    let is_release = std::env::var("PROFILE").as_deref() == Ok("release");

    if is_release {
        let windows = tauri_build::WindowsAttributes::new().app_manifest(
            r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="requireAdministrator" uiAccess="false" />
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>"#,
        );

        if let Err(err) = tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows)) {
            panic!("Ошибка сборки Tauri (release manifest): {err}");
        }
    } else if let Err(err) = tauri_build::try_build(tauri_build::Attributes::new()) {
        panic!("Ошибка сборки Tauri (dev): {err}");
    }
}
