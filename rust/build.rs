use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn parse_sdk_version(name: &str) -> Option<(u32, u32, u32, u32)> {
    let mut parts = name.split('.');
    let a = parts.next()?.parse().ok()?;
    let b = parts.next()?.parse().ok()?;
    let c = parts.next()?.parse().ok()?;
    let d = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((a, b, c, d))
}

fn find_windows_kits_rc() -> Option<PathBuf> {
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };
    let mut roots = Vec::new();
    if let Ok(pf86) = env::var("ProgramFiles(x86)") {
        roots.push(PathBuf::from(pf86).join("Windows Kits").join("10").join("bin"));
    }
    if let Ok(pf) = env::var("ProgramFiles") {
        roots.push(PathBuf::from(pf).join("Windows Kits").join("10").join("bin"));
    }
    roots.push(PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin"));

    let mut best: Option<((u32, u32, u32, u32), PathBuf)> = None;
    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(ver) = parse_sdk_version(&name) else {
                continue;
            };
            let cand = entry.path().join(arch).join("rc.exe");
            if cand.is_file() {
                let replace = match &best {
                    None => true,
                    Some((prev, _)) => ver > *prev,
                };
                if replace {
                    best = Some((ver, cand));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

fn try_compile_msvc(out_dir: &Path) -> Option<PathBuf> {
    let res_file = out_dir.join("app_res.res");
    let mut candidates: Vec<(PathBuf, bool)> = vec![(PathBuf::from("rc.exe"), true)];
    if let Some(sdk_rc) = find_windows_kits_rc() {
        candidates.push((sdk_rc, true));
    }
    candidates.push((PathBuf::from("llvm-rc"), false));

    for (tool, use_nologo) in candidates {
        let mut cmd = Command::new(&tool);
        if use_nologo {
            cmd.arg("/nologo");
        }
        cmd.arg("/fo").arg(&res_file).arg("app.rc");
        match cmd.status() {
            Ok(st) if st.success() => return Some(res_file),
            Ok(st) => {
                println!(
                    "cargo:warning=resource compiler {} exited with {st}",
                    tool.display()
                );
            }
            Err(_) => continue,
        }
    }
    None
}

fn try_compile_gnu(out_dir: &Path) -> Option<PathBuf> {
    let res_obj = out_dir.join("app_res.o");
    for tool in ["windres", "x86_64-w64-mingw32-windres", "llvm-windres"] {
        let status = Command::new(tool)
            .args(["app.rc", "-O", "coff", "-o"])
            .arg(&res_obj)
            .status();
        match status {
            Ok(st) if st.success() => return Some(res_obj),
            Ok(st) => {
                println!("cargo:warning={tool} exited with {st}");
            }
            Err(_) => continue,
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app_warn.ico");
    println!("cargo:rerun-if-changed=assets/app_crit.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if !Path::new("app.rc").exists() || !Path::new("assets/app.ico").exists() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    let compiled = if target_env == "msvc" {
        try_compile_msvc(&out_dir).or_else(|| try_compile_gnu(&out_dir))
    } else {
        try_compile_gnu(&out_dir)
    };

    if let Some(artifact) = compiled {
        println!("cargo:rustc-link-arg-bin=gauge={}", artifact.display());
    } else {
        println!(
            "cargo:warning=No Windows resource compiler (windres / rc.exe / llvm-rc) found; building gauge.exe without embedded icons/VERSIONINFO/manifest"
        );
    }
}
