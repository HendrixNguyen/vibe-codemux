use std::io;

/// Build the mount-point REPARSE_DATA_BUFFER for a canonical local DOS path.
/// Offsets and lengths count bytes, excluding the UTF-16 terminators.
pub(super) fn mount_point(path: &[u16]) -> io::Result<Vec<u8>> {
    let bad = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a local NTFS drive path within the reparse data limit",
        )
    };
    let prefix = [92, 92, 63, 92];
    let print = path.strip_prefix(&prefix).ok_or_else(bad)?;
    if print.len() < 3
        || !matches!(print[0], 65..=90 | 97..=122)
        || print[1..3] != [58, 92]
        || path.contains(&0)
        || path.len() > 4096
    {
        return Err(bad());
    }
    let size = 16 + 2 * (path.len() + print.len() + 2);
    if size > 16384 {
        return Err(bad());
    }
    let header = [
        3,
        0xa000,
        (size - 8) as u16,
        0,
        0,
        (2 * path.len()) as u16,
        (2 * path.len() + 2) as u16,
        (2 * print.len()) as u16,
    ];
    Ok(header
        .into_iter()
        .chain([92, 63, 63, 92])
        .chain(print.iter().copied())
        .chain([0])
        .chain(print.iter().copied())
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_point_wire_format_has_byte_lengths_and_terminated_names() {
        let path: Vec<_> = r"\\?\C:\a & 雪".encode_utf16().collect();
        let data = mount_point(&path).unwrap();
        let words: Vec<_> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|word| u16::from_le_bytes(*word))
            .collect();
        let name: Vec<_> = r"\??\C:\a & 雪".encode_utf16().collect();
        assert_eq!(
            &words[..8],
            &[
                3,
                0xa000,
                (data.len() - 8) as u16,
                0,
                0,
                (2 * name.len()) as u16,
                (2 * name.len() + 2) as u16,
                (2 * (path.len() - 4)) as u16
            ]
        );
        assert_eq!(&words[8..8 + name.len()], name);
        assert_eq!(words[8 + name.len()], 0);
        assert_eq!(&words[9 + name.len()..words.len() - 1], &path[4..]);
        assert_eq!(words.last(), Some(&0));
        assert!(mount_point(&[path, vec![97; 8192]].concat()).is_err());
    }
}
