fn main() {
    println!("cargo:rerun-if-changed=icons");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut r = winresource::WindowsResource::new();
    r.set("ProductName", "Trove").set("FileDescription", "Trove");
    r.set_icon_with_id("icons/trove.ico", "1");
    // In the order of `SIGNS` in windows.rs.
    for (i, name) in ["ok", "syncing", "attention", "paused"].iter().enumerate() {
        r.set_icon_with_id(&format!("icons/{name}.ico"), &(2 + i).to_string());
        r.set_icon_with_id(&format!("icons/{name}-sign.ico"), &(6 + i).to_string());
    }
    r.set_manifest(
        r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
<dependency><dependentAssembly><assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/></dependentAssembly></dependency>
<trustInfo xmlns="urn:schemas-microsoft-com:asm.v3"><security><requestedPrivileges><requestedExecutionLevel level="asInvoker" uiAccess="false"/></requestedPrivileges></security></trustInfo>
<compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1"><application><supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/></application></compatibility>
<application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings><longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware></windowsSettings></application>
</assembly>"#,
    );
    r.compile().expect("the icons and the manifest can be built in");
}
