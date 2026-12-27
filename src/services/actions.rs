//! Built-in file actions publish a completed sibling by rename.
use crate::rules::Action;
use anyhow::{Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(super) fn perform(action: Action, inputs: &[PathBuf], out: &Path) -> Result<()> {
    ensure!(
        inputs.len() == 1,
        "copy and symlink require exactly one input"
    );
    let source = inputs[0].canonicalize()?;
    let parent = out.parent().unwrap();
    let absolute = if parent.as_os_str().is_empty() {
        std::env::current_dir()?
    } else {
        parent.canonicalize()?
    };
    let name = out
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("expected output file name"))?;
    ensure!(
        !absolute.join(name).starts_with(&source),
        "output is inside its own input"
    );
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    match action {
        Action::Copy => {
            ensure!(
                source.is_file(),
                "copy needs a file, use foreach for a tree"
            );
            let mut file = fs::File::create_new(&tmp)?;
            let copied = (|| -> Result<()> {
                let mut src = fs::File::open(source)?;
                std::io::copy(&mut src, &mut file)?;
                file.set_permissions(src.metadata()?.permissions())?;
                Ok(())
            })();
            if let Err(e) = copied {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        }
        Action::Symlink => {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&source, &tmp)?;
            #[cfg(windows)]
            if source.is_dir() {
                std::os::windows::fs::symlink_dir(&source, &tmp)?;
            } else {
                std::os::windows::fs::symlink_file(&source, &tmp)?;
            }
            #[cfg(not(any(unix, windows)))]
            anyhow::bail!("symlink is unavailable on this host");
        }
    }
    if let Err(e) = fs::rename(&tmp, out) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}
