use std::fs;
use std::path::Path;

use iac_forge::surface::{Judgement, NoWidening, Surface, Waiver, Widening, judge};

use crate::SurfaceEcosystem;

fn widening(ecosystem: &SurfaceEcosystem) -> &'static dyn Widening {
    match ecosystem {
        #[cfg(feature = "ansible")]
        SurfaceEcosystem::Ansible => &ansible_forge::surface::WIDENING,
        #[allow(unreachable_patterns)]
        _ => &NoWidening,
    }
}

/// Read a surface from a saved JSON file, or extract it from an artifact directory.
///
/// # Errors
///
/// Returns an error if the path is neither a surface file nor an extractable artifact.
pub fn load(ecosystem: &SurfaceEcosystem, path: &Path) -> Result<Surface, Box<dyn std::error::Error>> {
    if path.is_file() && path.extension().is_some_and(|e| e == "json") {
        return Ok(serde_json::from_slice(&fs::read(path)?)?);
    }
    match ecosystem {
        #[cfg(feature = "ansible")]
        SurfaceEcosystem::Ansible => Ok(ansible_forge::surface::extract(path)?),
        #[allow(unreachable_patterns)]
        _ => Err(format!("no adapter compiled in for {ecosystem:?}").into()),
    }
}

#[must_use]
pub fn gate(ecosystem: &SurfaceEcosystem, old: &Path, new: &Path, waivers: Option<&Path>) -> Judgement {
    let waivers: Vec<Waiver> = match waivers {
        None => Vec::new(),
        Some(p) => match fs::read(p).map_err(|e| e.to_string()).and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string())) {
            Ok(w) => w,
            Err(e) => return Judgement::error(format!("waivers {}: {e}", p.display())),
        },
    };
    let old = match load(ecosystem, old) {
        Ok(s) => s,
        Err(e) => return Judgement::error(format!("old {}: {e}", old.display())),
    };
    let new = match load(ecosystem, new) {
        Ok(s) => s,
        Err(e) => return Judgement::error(format!("new {}: {e}", new.display())),
    };
    judge(&old, &new, widening(ecosystem)).with_waivers(&waivers)
}

#[cfg(all(test, feature = "ansible"))]
mod tests {
    use super::*;
    use iac_forge::surface::{Attr, Node, Verdict};

    fn write(dir: &Path, name: &str, options: &[&str]) -> std::path::PathBuf {
        let mut module = Node::new();
        for o in options {
            module.child("option", o, Node::new().attr("type", Attr::Type { name: "str".into() }));
        }
        let mut root = Node::new();
        root.child("module", "m", module);
        let s = Surface::new(ansible_forge::surface::ECOSYSTEM, "x.y", "1", root);
        let p = dir.join(name);
        fs::write(&p, serde_json::to_vec(&s).unwrap()).unwrap();
        p
    }

    #[test]
    fn gate_reads_surface_files_and_honours_a_recorded_waiver() {
        let dir = tempfile::TempDir::new().unwrap();
        let old = write(dir.path(), "old.json", &["a", "b"]);
        let new = write(dir.path(), "new.json", &["a"]);
        let j = gate(&SurfaceEcosystem::Ansible, &old, &new, None);
        assert_eq!(j.verdict, Verdict::Narrowed);
        let waivers = dir.path().join("waivers.json");
        fs::write(&waivers, r#"[{"kind":"removed","path":["module:m","option:b"],"reason":"r"}]"#).unwrap();
        let j = gate(&SurfaceEcosystem::Ansible, &old, &new, Some(&waivers));
        assert_eq!(j.verdict.exit_code(), 0, "{j:?}");
        let j = gate(&SurfaceEcosystem::Ansible, &old, &new, Some(&dir.path().join("absent.json")));
        assert_eq!(j.verdict.exit_code(), 2);
    }
}
