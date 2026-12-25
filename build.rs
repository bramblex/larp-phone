use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let launcher = env::var("CARGO_PKG_NAME").unwrap() == "larp-launcher";
    let (root, bin, pages): (_, _, &[&str]) = if launcher {
        (manifest.join("../.."), "Launcher", &["launcher_ui.html"])
    } else {
        (
            manifest.clone(),
            "larp-phone",
            &["manager_ui.html", "os_ui.html"],
        )
    };
    let brand = root.join("brand");
    for page in pages {
        let template = manifest.join("src").join(page);
        let logo = brand.join(if *page == "os_ui.html" {
            "logo-small.svg"
        } else {
            "logo.svg"
        });
        println!("cargo:rerun-if-changed={}", template.display());
        println!("cargo:rerun-if-changed={}", logo.display());
        let html = fs::read_to_string(template).unwrap();
        assert_eq!(html.matches("<!--VP_LOGO-->").count(), 1, "{page}");
        fs::write(
            out.join(page),
            html.replace("<!--VP_LOGO-->", &fs::read_to_string(logo).unwrap()),
        )
        .unwrap();
    }

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let icon = brand.join("vice-phone.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    let rc = out.join("brand.rc");
    fs::write(
        &rc,
        format!(
            "1 ICON \"{}\"\n",
            icon.display().to_string().replace('\\', "\\\\")
        ),
    )
    .unwrap();
    let res = out.join("brand.res");
    let status = Command::new(resource_compiler())
        .args(["/nologo", "/fo"])
        .arg(&res)
        .arg(rc)
        .status()
        .expect("Windows SDK rc.exe is required to embed the Vice Phone icon");
    assert!(status.success(), "rc.exe exited with {status}");
    println!("cargo:rustc-link-arg-bin={bin}={}", res.display());
}

// Cargo can be launched outside a Visual Studio developer shell.
fn resource_compiler() -> PathBuf {
    println!("cargo:rerun-if-env-changed=PATH");
    if let Some(path) = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|p| p.join("rc.exe"))
        .find(|p| p.is_file())
    {
        return path;
    }
    let kits = PathBuf::from(env::var_os("ProgramFiles(x86)").unwrap_or_default())
        .join("Windows Kits/10/bin");
    fs::read_dir(kits)
        .into_iter()
        .flatten()
        .flatten()
        .map(|dir| dir.path().join("x64/rc.exe"))
        .filter(|path| path.is_file())
        .max()
        .expect("Install the Windows SDK or add rc.exe to the build PATH")
}
