fn main() {
    println!("cargo:rerun-if-changed=../../packaging/icons/localith.ico");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../packaging/icons/localith.ico");
        res.set("FileDescription", "Localith");
        res.set("ProductName", "Localith");
        if let Err(err) = res.compile() {
            println!("cargo:warning=failed to compile Windows icon resource: {err}");
            std::process::exit(1);
        }
    }
}
