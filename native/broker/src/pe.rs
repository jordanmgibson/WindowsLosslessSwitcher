//! Bounded PE export lookup; locating our DLL entry point never executes it locally.
/// Read only ordinary import DLL names, used to stage the installed generated-
/// audio test's exact dependencies. Delay imports are not proactively loaded.
pub fn imported_dlls(bytes: &[u8]) -> Result<Vec<String>, &'static str> {
    fn word(b: &[u8], p: usize) -> Result<u16, &'static str> {
        Ok(u16::from_le_bytes(
            b.get(p..p.checked_add(2).ok_or("overflow")?)
                .ok_or("truncated PE")?
                .try_into()
                .map_err(|_| "field")?,
        ))
    }
    fn dword(b: &[u8], p: usize) -> Result<u32, &'static str> {
        Ok(u32::from_le_bytes(
            b.get(p..p.checked_add(4).ok_or("overflow")?)
                .ok_or("truncated PE")?
                .try_into()
                .map_err(|_| "field")?,
        ))
    }
    if bytes.get(..2) != Some(b"MZ") {
        return Err("not PE");
    }
    let pe = dword(bytes, 0x3c)? as usize;
    if bytes.get(pe..pe.checked_add(4).ok_or("overflow")?) != Some(b"PE\0\0")
        || word(bytes, pe + 4)? != 0x8664
    {
        return Err("expected x64 PE");
    }
    let count = word(bytes, pe + 6)? as usize;
    let opt = pe + 24;
    let opt_size = word(bytes, pe + 20)? as usize;
    if count > 96 || opt_size < 128 || word(bytes, opt)? != 0x20b {
        return Err("invalid optional header");
    }
    let sections = opt + opt_size;
    let offset = |rva: u32| -> Result<usize, &'static str> {
        for index in 0..count {
            let s = sections + index * 40;
            let start = dword(bytes, s + 12)?;
            if let Some(delta) = rva.checked_sub(start)
                && delta < dword(bytes, s + 16)?
            {
                return (dword(bytes, s + 20)? as usize)
                    .checked_add(delta as usize)
                    .filter(|p| *p < bytes.len())
                    .ok_or("invalid RVA");
            }
        }
        Err("RVA not in file")
    };
    let rva = dword(bytes, opt + 120)?;
    let size = dword(bytes, opt + 124)? as usize;
    if rva == 0 && size == 0 {
        return Ok(Vec::new());
    }
    if !(20..=20 * 256).contains(&size) {
        return Err("invalid import directory size");
    }
    let mut dlls = Vec::new();
    for index in 0..size / 20 {
        let rva = rva.checked_add((index * 20) as u32).ok_or("overflow")?;
        let at = offset(rva)?;
        if bytes
            .get(at..at + 20)
            .ok_or("truncated import")?
            .iter()
            .all(|v| *v == 0)
        {
            return Ok(dlls);
        }
        let name = offset(dword(bytes, at + 12)?)?;
        let tail = bytes.get(name..).ok_or("truncated name")?;
        let end = tail
            .iter()
            .take(128)
            .position(|v| *v == 0)
            .ok_or("unterminated DLL name")?;
        let name = std::str::from_utf8(&tail[..end]).map_err(|_| "non-UTF8 DLL name")?;
        if name.is_empty()
            || !name.to_ascii_lowercase().ends_with(".dll")
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        {
            return Err("unsafe DLL basename");
        }
        dlls.push(name.to_owned());
    }
    Err("unterminated import directory")
}

/// The RVA of `symbol` in a PE file as stored on disk.
pub fn export_rva(bytes: &[u8], symbol: &str) -> Result<usize, &'static str> {
    export_rva_in(bytes, symbol, false)
}

/// The RVA of `symbol` in a PE image as the loader mapped it, where every
/// section sits at its RVA (for example one read from another process).
pub fn mapped_export_rva(bytes: &[u8], symbol: &str) -> Result<usize, &'static str> {
    export_rva_in(bytes, symbol, true)
}

fn export_rva_in(bytes: &[u8], symbol: &str, mapped: bool) -> Result<usize, &'static str> {
    fn u16at(b: &[u8], p: usize) -> Result<u16, &'static str> {
        Ok(u16::from_le_bytes(
            b.get(p..p.checked_add(2).ok_or("offset overflow")?)
                .ok_or("truncated PE")?
                .try_into()
                .map_err(|_| "PE field")?,
        ))
    }
    fn u32at(b: &[u8], p: usize) -> Result<u32, &'static str> {
        Ok(u32::from_le_bytes(
            b.get(p..p.checked_add(4).ok_or("offset overflow")?)
                .ok_or("truncated PE")?
                .try_into()
                .map_err(|_| "PE field")?,
        ))
    }
    if bytes.get(..2) != Some(b"MZ") {
        return Err("not a PE image");
    }
    let pe = u32at(bytes, 0x3c)? as usize;
    if bytes.get(pe..pe.checked_add(4).ok_or("offset overflow")?) != Some(b"PE\0\0")
        || u16at(bytes, pe + 4)? != 0x8664
    {
        return Err("observer must be native x64 PE");
    }
    let count = u16at(bytes, pe + 6)? as usize;
    let opt = pe + 24;
    if count > 96 || u16at(bytes, opt)? != 0x20b || u16at(bytes, pe + 20)? < 120 {
        return Err("unsupported PE header");
    }
    let sections = opt + u16at(bytes, pe + 20)? as usize;
    let offset = |rva: u32| -> Result<usize, &'static str> {
        if mapped {
            return Some(rva as usize)
                .filter(|p| *p < bytes.len())
                .ok_or("PE RVA out of bounds");
        }
        for i in 0..count {
            let s = sections + i * 40;
            let address = u32at(bytes, s + 12)?;
            let size = u32at(bytes, s + 16)?;
            if let Some(delta) = rva.checked_sub(address)
                && delta < size
            {
                return (u32at(bytes, s + 20)? as usize)
                    .checked_add(delta as usize)
                    .filter(|p| *p < bytes.len())
                    .ok_or("PE RVA out of bounds");
            }
        }
        Err("PE RVA not backed by file data")
    };
    let export = u32at(bytes, opt + 112)?;
    let export_size = u32at(bytes, opt + 116)?;
    let dir = offset(export)?;
    let n = u32at(bytes, dir + 24)? as usize;
    if n > 4096 {
        return Err("too many PE exports");
    }
    let functions = offset(u32at(bytes, dir + 28)?)?;
    let names = offset(u32at(bytes, dir + 32)?)?;
    let ordinals = offset(u32at(bytes, dir + 36)?)?;
    for i in 0..n {
        let p = offset(u32at(bytes, names + i * 4)?)?;
        let tail = bytes.get(p..).ok_or("invalid export name")?;
        let length = tail
            .iter()
            .take(128)
            .position(|c| *c == 0)
            .ok_or("invalid export name")?;
        if &tail[..length] == symbol.as_bytes() {
            let ordinal = u16at(bytes, ordinals + i * 2)? as usize;
            if ordinal >= u32at(bytes, dir + 20)? as usize {
                return Err("invalid export ordinal");
            }
            let function = u32at(bytes, functions + ordinal * 4)?;
            if function >= export && function < export.saturating_add(export_size) {
                return Err("forwarded observer export");
            }
            offset(function)?;
            return Ok(function as usize);
        }
    }
    Err("observer export missing")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn import_image(name: &str) -> Vec<u8> {
        let mut b = vec![0; 1024];
        b[..2].copy_from_slice(b"MZ");
        b[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        b[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        b[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
        b[0x94..0x96].copy_from_slice(&240u16.to_le_bytes());
        b[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());
        b[0x110..0x114].copy_from_slice(&0x1000u32.to_le_bytes());
        b[0x114..0x118].copy_from_slice(&40u32.to_le_bytes());
        b[0x194..0x198].copy_from_slice(&0x1000u32.to_le_bytes());
        b[0x198..0x19c].copy_from_slice(&512u32.to_le_bytes());
        b[0x19c..0x1a0].copy_from_slice(&512u32.to_le_bytes());
        b[524..528].copy_from_slice(&0x1080u32.to_le_bytes());
        b[640..640 + name.len()].copy_from_slice(name.as_bytes());
        b
    }
    #[test]
    fn imports_reject_paths_and_unterminated_tables() {
        assert_eq!(
            imported_dlls(&import_image("CoreFoundation.dll")).unwrap(),
            ["CoreFoundation.dll"]
        );
        assert!(imported_dlls(&import_image("../outside.dll")).is_err());
        let mut truncated = import_image("CoreFoundation.dll");
        truncated[0x114..0x118].copy_from_slice(&20u32.to_le_bytes());
        assert!(imported_dlls(&truncated).is_err());
        let mut unbacked = import_image("CoreFoundation.dll");
        unbacked[524..528].copy_from_slice(&0xffffu32.to_le_bytes());
        assert!(imported_dlls(&unbacked).is_err());
    }
    /// A one-export image, laid out as on disk (section data at 0x400) or as
    /// mapped (section data at its RVA, 0x1000).
    fn export_image(mapped: bool) -> Vec<u8> {
        let base = if mapped { 0x1000 } else { 0x400 };
        let mut b = vec![0; base + 0x200];
        let mut put = |at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(0x3c, 0x80);
        put(0x108, 0x1000); // export directory RVA
        put(0x10c, 0x80); // and size
        put(0x188 + 12, 0x1000); // section RVA
        put(0x188 + 16, 0x200); // and size
        put(0x188 + 20, base as u32); // where its data is
        let at = |rva: usize| base + rva - 0x1000;
        put(at(0x1000) + 20, 1); // functions
        put(at(0x1000) + 24, 1); // names
        put(at(0x1000) + 28, 0x1040);
        put(at(0x1000) + 32, 0x1050);
        put(at(0x1000) + 36, 0x1060);
        put(at(0x1040), 0x1100);
        put(at(0x1050), 0x1070);
        b[..2].copy_from_slice(b"MZ");
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        b[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        b[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
        b[0x94..0x96].copy_from_slice(&240u16.to_le_bytes());
        b[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());
        let name = b"apple_source_active";
        b[at(0x1070)..at(0x1070) + name.len()].copy_from_slice(name);
        b
    }
    #[test]
    fn exports_are_found_in_file_and_mapped_layouts() {
        assert_eq!(
            export_rva(&export_image(false), "apple_source_active"),
            Ok(0x1100)
        );
        assert_eq!(
            mapped_export_rva(&export_image(true), "apple_source_active"),
            Ok(0x1100)
        );
        // A file image read as mapped points into the wrong bytes.
        assert!(mapped_export_rva(&export_image(false), "apple_source_active").is_err());
        assert!(mapped_export_rva(&export_image(true), "apple_source_start").is_err());
    }
    #[test]
    fn malformed_images_do_not_panic() {
        for length in 0..256 {
            assert!(export_rva(&vec![0; length], "apple_source_start").is_err());
            assert!(mapped_export_rva(&vec![0; length], "apple_source_start").is_err());
            assert!(imported_dlls(&vec![0; length]).is_err());
        }
        let mut b = vec![0u8; 128];
        b[..2].copy_from_slice(b"MZ");
        b[0x3c..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(export_rva(&b, "x").is_err());
    }
}
