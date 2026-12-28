//! `cargo xtask bump <patch|minor|major|beta|beta-minor|beta-major> [--push]`: sobe a versão
//! do workspace (`Cargo.toml` + `Cargo.lock`), commita `🔖 vX.Y.Z` e cria a tag anotada. Com
//! `--push`, envia branch + tag e o `release.yml` publica a release; a de um beta
//! (`vX.Y.Z-beta.N`) sai como pre-release.

use semver::{Prerelease, Version};

use crate::USAGE;
use crate::cmd::{output, root, run};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Patch,
    Minor,
    Major,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Bump {
    /// Versão estável. A partir de um beta, a final dele, se já for desse tamanho.
    Stable(Part),
    /// Próximo beta: o seguinte do atual ou, numa versão estável, o primeiro do próximo patch.
    Beta,
    /// Primeiro beta da próxima minor ou major.
    FirstBeta(Part),
}

fn parse_bump(s: &str) -> Option<Bump> {
    Some(match s {
        "patch" => Bump::Stable(Part::Patch),
        "minor" => Bump::Stable(Part::Minor),
        "major" => Bump::Stable(Part::Major),
        "beta" => Bump::Beta,
        "beta-minor" => Bump::FirstBeta(Part::Minor),
        "beta-major" => Bump::FirstBeta(Part::Major),
        _ => return None,
    })
}

fn next(v: &Version, part: Part) -> Version {
    match part {
        Part::Patch => Version::new(v.major, v.minor, v.patch + 1),
        Part::Minor => Version::new(v.major, v.minor + 1, 0),
        Part::Major => Version::new(v.major + 1, 0, 0),
    }
}

fn beta(v: Version, n: u64) -> Result<Version, String> {
    let pre = Prerelease::new(&format!("beta.{n}")).map_err(|e| e.to_string())?;
    Ok(Version { pre, ..v })
}

fn bumped(old: &Version, bump: Bump) -> Result<Version, String> {
    let base = Version::new(old.major, old.minor, old.patch);
    match bump {
        Bump::Stable(part) => {
            // `0.2.0-beta.3` já é um beta da próxima patch e da próxima minor, mas não da major.
            let is_its_final = !old.pre.is_empty()
                && match part {
                    Part::Patch => true,
                    Part::Minor => old.patch == 0,
                    Part::Major => old.minor == 0 && old.patch == 0,
                };
            Ok(if is_its_final { base } else { next(old, part) })
        }
        Bump::Beta if old.pre.is_empty() => beta(next(old, Part::Patch), 0),
        Bump::Beta => {
            let n: u64 = old
                .pre
                .strip_prefix("beta.")
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| format!("{old} não é um beta (X.Y.Z-beta.N)"))?;
            beta(base, n + 1)
        }
        Bump::FirstBeta(part) => beta(next(old, part), 0),
    }
}

/// Troca o `version = "x.y.z"` da seção `[workspace.package]` do `Cargo.toml` raiz.
/// Devolve o manifesto novo e as versões antiga/nova.
fn bump_manifest(manifest: &str, bump: Bump) -> Result<(String, Version, Version), String> {
    let mut section = "";
    let mut found = None;
    let mut lines: Vec<String> = Vec::new();
    for line in manifest.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            section = t;
        } else if section == "[workspace.package]"
            && found.is_none()
            && let Some(rest) = t.strip_prefix("version")
            && let Some(value) = rest.trim_start().strip_prefix('=')
        {
            let value = value.trim();
            let old = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .and_then(|v| Version::parse(v).ok())
                .ok_or_else(|| format!("versão inválida no Cargo.toml: {value}"))?;
            let new = bumped(&old, bump)?;
            lines.push(format!("version = \"{new}\""));
            found = Some((old, new));
            continue;
        }
        lines.push(line.to_string());
    }
    let (old, new) = found.ok_or("`version` não encontrado em [workspace.package]")?;
    let mut out = lines.join("\n");
    if manifest.ends_with('\n') {
        out.push('\n');
    }
    Ok((out, old, new))
}

pub fn bump(args: Vec<String>) -> Result<(), String> {
    let mut bump = None;
    let mut push = false;
    for a in &args {
        match a.as_str() {
            "--push" => push = true,
            a => bump = Some(parse_bump(a).ok_or(USAGE)?),
        }
    }
    let bump = bump.ok_or(USAGE)?;

    if !output("git", &["status", "--porcelain"])?.trim().is_empty() {
        return Err("working tree com alterações: commite ou descarte antes do bump".into());
    }

    let path = root().join("Cargo.toml");
    let manifest =
        std::fs::read_to_string(&path).map_err(|e| format!("lendo {}: {e}", path.display()))?;
    let (new_manifest, old, new) = bump_manifest(&manifest, bump)?;
    let tag = format!("v{new}");
    if !output("git", &["tag", "--list", &tag])?.trim().is_empty() {
        return Err(format!("a tag {tag} já existe"));
    }

    std::fs::write(&path, new_manifest).map_err(|e| format!("gravando {}: {e}", path.display()))?;
    // Atualiza só as versões dos crates do workspace no Cargo.lock.
    run("cargo", &["update", "--workspace", "--quiet"])?;
    run("git", &["add", "Cargo.toml", "Cargo.lock"])?;
    run("git", &["commit", "--quiet", "-m", &format!("🔖 {tag}")])?;
    run("git", &["tag", "-a", &tag, "-m", &tag])?;
    println!("{old} -> {tag} (commit + tag criados)");

    if push {
        run("git", &["push", "--quiet"])?;
        run("git", &["push", "--quiet", "origin", &tag])?;
        let what = if new.pre.is_empty() {
            "release"
        } else {
            "pre-release"
        };
        println!("branch e {tag} enviados: o release.yml vai publicar a {what}");
    } else {
        println!("para publicar: git push; git push origin {tag}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "[workspace]\nmembers = [\"a\"]\n\n[workspace.package]\nversion = \"0.1.9\"\nedition = \"2024\"\n\n[workspace.dependencies]\nfoo = { version = \"1\" }\n";

    /// `bump` como na linha de comando.
    fn bump(from: &str, how: &str) -> String {
        let from = Version::parse(from).unwrap();
        bumped(&from, parse_bump(how).unwrap()).unwrap().to_string()
    }

    #[test]
    fn bumps_each_part() {
        assert_eq!(bump("1.2.3", "patch"), "1.2.4");
        assert_eq!(bump("1.2.3", "minor"), "1.3.0");
        assert_eq!(bump("1.2.3", "major"), "2.0.0");
        assert_eq!(parse_bump("stable"), None);
    }

    #[test]
    fn betas_come_before_their_final_version() {
        assert_eq!(bump("0.1.7", "beta"), "0.1.8-beta.0");
        assert_eq!(bump("0.1.8-beta.0", "beta"), "0.1.8-beta.1");
        assert_eq!(bump("0.1.8-beta.9", "beta"), "0.1.8-beta.10");
        assert_eq!(bump("0.1.7", "beta-minor"), "0.2.0-beta.0");
        assert_eq!(bump("0.1.7", "beta-major"), "1.0.0-beta.0");
        assert_eq!(bump("0.1.8-beta.1", "beta-minor"), "0.2.0-beta.0");
        // Sempre para a frente, na ordem que o atualizador usa.
        for from in ["0.1.7", "0.1.8-beta.1", "0.2.0-beta.3", "1.0.0-beta.0"] {
            for how in [
                "patch",
                "minor",
                "major",
                "beta",
                "beta-minor",
                "beta-major",
            ] {
                let to = Version::parse(&bump(from, how)).unwrap();
                assert!(to > Version::parse(from).unwrap(), "{from} {how} -> {to}");
            }
        }
        let rc = Version::parse("1.0.0-rc.1").unwrap();
        assert!(bumped(&rc, Bump::Beta).is_err());
    }

    #[test]
    fn a_beta_ends_in_its_final_version() {
        assert_eq!(bump("0.1.8-beta.1", "patch"), "0.1.8");
        assert_eq!(bump("0.1.8-beta.1", "minor"), "0.2.0");
        assert_eq!(bump("0.2.0-beta.3", "patch"), "0.2.0");
        assert_eq!(bump("0.2.0-beta.3", "minor"), "0.2.0");
        assert_eq!(bump("0.2.0-beta.3", "major"), "1.0.0");
        assert_eq!(bump("1.0.0-beta.3", "major"), "1.0.0");
    }

    #[test]
    fn rewrites_only_the_workspace_package_version() {
        let (out, old, new) = bump_manifest(MANIFEST, Bump::FirstBeta(Part::Minor)).unwrap();
        assert_eq!(old.to_string(), "0.1.9");
        assert_eq!(new.to_string(), "0.2.0-beta.0");
        assert_eq!(
            out,
            MANIFEST.replace("version = \"0.1.9\"", "version = \"0.2.0-beta.0\"")
        );
    }

    #[test]
    fn errors_without_workspace_version() {
        assert!(bump_manifest("[package]\nversion = \"1.0.0\"\n", Bump::Beta).is_err());
    }
}
