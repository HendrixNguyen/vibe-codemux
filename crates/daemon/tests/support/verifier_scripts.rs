#![allow(dead_code)]

#[cfg(windows)]
use std::fs;
use std::path::Path;

pub fn os_shell_quote(arg: &str) -> String {
    #[cfg(unix)]
    {
        shell_words::quote(arg).into_owned()
    }
    #[cfg(windows)]
    {
        assert!(
            !arg.contains('"') && !arg.contains('%'),
            "windows shell quote does not allow '\"' or '%' in {arg:?}"
        );
        format!("\"{arg}\"")
    }
}

/// Returns a shell command that spawns a 3-level subtree (parent -> child -> grandchild),
/// creates `started` once the grandchild is running, blocks on `release`, and writes
/// `survived_parent` / `survived_child` / `survived_grandchild` if any process survives.
pub fn subtree_wait_cmd(markers: &Path, release: &Path, started: &Path) -> String {
    #[cfg(unix)]
    {
        format!(
            "trap '' TERM
             sh -c '
               trap \"\" TERM
               sh -c \"
                 trap \\\"\\\" TERM
                 touch {s}
                 while [ ! -f {r} ]; do sleep 0.05; done
                 touch {p}/survived_grandchild
               \" &
               while [ ! -f {r} ]; do sleep 0.05; done
               touch {p}/survived_child
             ' &
             while [ ! -f {r} ]; do sleep 0.05; done
             touch {p}/survived_parent",
            s = started.display(),
            r = release.display(),
            p = markers.display(),
        )
    }
    #[cfg(windows)]
    {
        let grandchild = markers.join("grandchild.cmd");
        let child = markers.join("child.cmd");
        fs::write(
            &grandchild,
            format!(
                "@echo off\r\ntype nul > \"{s}\"\r\n:loop\r\nif exist \"{r}\" goto done\r\ngoto loop\r\n:done\r\ntype nul > \"{p}\\survived_grandchild\"\r\n",
                s = started.display(),
                r = release.display(),
                p = markers.display(),
            ),
        )
        .unwrap();
        fs::write(
            &child,
            format!(
                "@echo off\r\nstart /b cmd /c \"{g}\"\r\n:loop\r\nif exist \"{r}\" goto done\r\ngoto loop\r\n:done\r\ntype nul > \"{p}\\survived_child\"\r\n",
                g = grandchild.display(),
                r = release.display(),
                p = markers.display(),
            ),
        )
        .unwrap();
        format!("cmd /c \"{}\"", child.display())
    }
}

pub fn pipe_holding_grandchild_exit0_cmd(markers: &Path, release: &Path) -> String {
    #[cfg(unix)]
    {
        format!(
            "(while [ ! -f {r} ]; do sleep 0.05; done; touch {p}/survived_grandchild) & exit 0",
            r = release.display(),
            p = markers.display(),
        )
    }
    #[cfg(windows)]
    {
        let child = markers.join("pipe_child.cmd");
        fs::write(
            &child,
            format!(
                "@echo off\r\n:loop\r\nif exist \"{r}\" goto done\r\ngoto loop\r\n:done\r\ntype nul > \"{p}\\survived_grandchild\"\r\n",
                r = release.display(),
                p = markers.display(),
            ),
        )
        .unwrap();
        format!("start /b cmd /c \"{}\" & exit 0", child.display())
    }
}

pub fn assert_no_survivors(markers: &Path) {
    assert!(!markers.join("survived_parent").exists());
    assert!(!markers.join("survived_child").exists());
    assert!(!markers.join("survived_grandchild").exists());
}
