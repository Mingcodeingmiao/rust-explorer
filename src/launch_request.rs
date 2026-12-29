//! Explicit folder opening / reveal requests from other programs.
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LaunchRequest {
    pub folder: PathBuf,
    pub select: Vec<PathBuf>,
}

fn canonical(path: &Path) -> Result<PathBuf> {
    let path = match path.canonicalize() {
        Ok(path) => path,
        // RAM disks and some virtual filesystems reject GetFinalPathNameByHandle
        // with ERROR_INVALID_FUNCTION even though the path exists. Keep the
        // absolute spelling instead of refusing to open the folder.
        Err(_) if path.exists() => std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
        Err(error) => {
            return Err(error).with_context(|| format!("找不到项目：{}", path.display()));
        }
    };
    let text = path.to_string_lossy();
    Ok(if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else {
        text.strip_prefix(r"\\?\")
            .map(PathBuf::from)
            .unwrap_or(path)
    })
}
pub fn parse(args: &[OsString]) -> Result<Option<LaunchRequest>> {
    let Some(first) = args.first() else {
        return Ok(None);
    };
    let text = first.to_string_lossy();
    let lower = text.to_ascii_lowercase();
    let (reveal, targets): (bool, Vec<OsString>) = if matches!(
        lower.as_str(),
        "--select" | "/select" | "/select," | "-select"
    ) {
        (true, args[1..].to_vec())
    } else if lower.starts_with("/select,") {
        let mut values = vec![OsString::from(&text[8..])];
        values.extend_from_slice(&args[1..]);
        (true, values)
    } else if matches!(lower.as_str(), "--open-folder" | "--browse-folder") {
        (false, args[1..].to_vec())
    } else if !text.starts_with('-') && Path::new(first).exists() {
        (false, vec![first.clone()])
    } else {
        return Ok(None);
    };
    resolve_targets(
        targets.iter().map(|target| {
            let path = Path::new(target);
            target
                .to_str()
                .map_or(path, |text| Path::new(text.trim_matches('"')))
        }),
        reveal,
    )
    .map(Some)
}

pub(crate) fn shell_target(path: &Path, reveal: bool) -> Result<LaunchRequest> {
    resolve_targets(std::iter::once(path), reveal)
}

fn resolve_targets<'a>(
    targets: impl IntoIterator<Item = &'a Path>,
    reveal: bool,
) -> Result<LaunchRequest> {
    let mut selected = vec![];
    let mut folder = None;
    for target in targets {
        let path = if reveal || target.is_file() {
            // Resolve the containing folder, but keep a link as the selected item.
            let target = std::path::absolute(target)?;
            let parent = target.parent().context("Cannot reveal a filesystem root")?;
            let name = target.file_name().context("Missing selection name")?;
            let path = canonical(parent)?.join(name);
            std::fs::symlink_metadata(&path)
                .with_context(|| format!("Cannot locate {}", path.display()))?;
            path
        } else {
            canonical(target)?
        };
        let parent = if reveal || path.is_file() {
            selected.push(path.clone());
            path.parent().context("无法定位根目录本身")?.to_path_buf()
        } else {
            ensure!(path.is_dir(), "目标不是文件夹");
            path
        };
        ensure!(
            folder.as_ref().is_none_or(|f| f == &parent),
            "一次定位的项目必须位于同一文件夹"
        );
        folder = Some(parent);
    }
    Ok(LaunchRequest {
        folder: folder.context("Missing folder or selection target")?,
        select: selected,
    })
}
pub fn current() -> Result<Option<LaunchRequest>> {
    parse(&std::env::args_os().skip(1).collect::<Vec<_>>())
}

/// A different file must not replace a tab's existing reveal target.
pub fn find_reveal_tab<'a>(
    request: &LaunchRequest,
    tabs: impl Iterator<Item = (usize, &'a Path, &'a [PathBuf])>,
) -> Option<usize> {
    let mut empty = None;
    for (index, folder, targets) in tabs {
        if folder != request.folder {
            continue;
        }
        if request.select.is_empty()
            || (targets.len() == request.select.len()
                && request.select.iter().all(|path| targets.contains(path)))
        {
            return Some(index);
        }
        if targets.is_empty() && empty.is_none() {
            empty = Some(index);
        }
    }
    empty
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn external_reveal_keeps_different_files_in_separate_tabs() {
        let folder = PathBuf::from(r"C:\reveal");
        let a = folder.join("a.txt");
        let b = folder.join("b.txt");
        let mut tabs = vec![(folder.clone(), vec![a.clone()])];
        let request = LaunchRequest {
            folder: folder.clone(),
            select: vec![b.clone()],
        };
        let find = |tabs: &Vec<(PathBuf, Vec<PathBuf>)>, request: &LaunchRequest| {
            find_reveal_tab(
                request,
                tabs.iter()
                    .enumerate()
                    .map(|(i, (p, t))| (i, p.as_path(), t.as_slice())),
            )
        };
        assert_eq!(find(&tabs, &request), None);
        tabs.push((folder.clone(), vec![b]));
        assert_eq!(find(&tabs, &request), Some(1));
        assert_eq!(
            find(
                &tabs,
                &LaunchRequest {
                    folder: folder.clone(),
                    select: vec![a]
                }
            ),
            Some(0)
        );
        assert_eq!(
            find(
                &tabs,
                &LaunchRequest {
                    folder: folder.clone(),
                    select: vec![]
                }
            ),
            Some(0)
        );
        tabs.push((folder.clone(), vec![]));
        assert_eq!(
            find(
                &tabs,
                &LaunchRequest {
                    folder: folder.clone(),
                    select: vec![folder.join("c.txt")]
                }
            ),
            Some(2)
        );
    }
    #[cfg(windows)]
    #[test]
    fn reveal_preserves_directory_junction_name() {
        let root = std::env::temp_dir().join(format!("re-reveal-junction-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let destination = root.join("actual");
        let link = root.join("alias");
        std::fs::create_dir(&destination).unwrap();
        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&destination)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let request = shell_target(&link, true).unwrap();
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir(&destination).unwrap();
        std::fs::remove_dir(&root).unwrap();
        assert_eq!(request.select, [request.folder.join("alias")]);
    }

    #[test]
    fn reveal_supports_explorer_syntax_unicode_commas_and_multiple_targets() {
        let dir = std::env::temp_dir().join(format!("re-reveal-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let a = dir.join("中文 空格,文件.txt");
        let b = dir.join("second.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        for args in [
            vec!["--select".into(), a.clone().into_os_string()],
            vec![format!("/select,{}", a.display()).into()],
            vec!["/select,".into(), a.clone().into_os_string()],
        ] {
            let request = parse(&args).unwrap().unwrap();
            assert_eq!(request.folder, canonical(&dir).unwrap());
            assert_eq!(request.select, vec![canonical(&a).unwrap()]);
        }
        let request = parse(&[
            "--select".into(),
            a.clone().into_os_string(),
            b.clone().into_os_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(request.select.len(), 2);
        assert_eq!(
            shell_target(&a, true).unwrap(),
            parse(&["--select".into(), a.clone().into_os_string()])
                .unwrap()
                .unwrap()
        );
        assert_eq!(
            shell_target(&dir, false).unwrap(),
            parse(&["--open-folder".into(), dir.clone().into_os_string()])
                .unwrap()
                .unwrap()
        );
        let request = parse(&["--open-folder".into(), a.clone().into_os_string()])
            .unwrap()
            .unwrap();
        assert_eq!(request.select.len(), 1);
        assert!(parse(&["--select".into()]).is_err());
        assert!(parse(&["--shell".into()]).unwrap().is_none());
        std::fs::remove_file(a).unwrap();
        std::fs::remove_file(b).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
