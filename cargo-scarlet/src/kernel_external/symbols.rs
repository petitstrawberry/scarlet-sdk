//! Patch the reserved runtime symbol table without relocating any ELF section.
use super::*;

const SECTION: &str = ".scarlet_ksyms";
const START: &str = "__SCARLET_KSYMS_START";
const END: &str = "__SCARLET_KSYMS_END";

#[derive(Clone, Copy, Debug, clap::ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Mode {
    Auto,
    Required,
    Off,
}

#[derive(Debug, Serialize)]
pub(crate) struct Report {
    mode: Mode,
    status: &'static str,
    format: &'static str,
    count: usize,
    payload_bytes: usize,
    capacity_bytes: usize,
}
impl Report {
    fn skipped(mode: Mode, status: &'static str) -> Self {
        Self {
            mode,
            status,
            format: "scarlet-ksyms-v1",
            count: 0,
            payload_bytes: 0,
            capacity_bytes: 0,
        }
    }
}

pub(crate) fn process(path: &Path, mode: Mode) -> Result<Report, String> {
    if matches!(mode, Mode::Off) {
        return Ok(Report::skipped(mode, "disabled"));
    }
    let data = fs::read(path).map_err(|e| format!("read kernel ELF: {e}"))?;
    let (patch, report) = prepare(&data, mode)?;
    if let Some((offset, bytes)) = patch {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        file.write_all(&bytes).map_err(|e| e.to_string())?;
        eprintln!(
            "cargo-scarlet: kernel symbols: {} entries, {} / {} bytes",
            report.count, report.payload_bytes, report.capacity_bytes
        );
    }
    Ok(report)
}

type Patch = Option<(u64, Vec<u8>)>;
fn prepare(data: &[u8], mode: Mode) -> Result<(Patch, Report), String> {
    let required = matches!(mode, Mode::Required);
    if !data.starts_with(b"\x7fELF") {
        return if required {
            Err("symbol processing requires an ELF executable".into())
        } else {
            Ok((None, Report::skipped(mode, "not-elf")))
        };
    }
    let elf = Elf::parse(data)?;
    let mut matching = elf
        .sections
        .iter()
        .filter(|s| elf.section_name(s).is_ok_and(|name| name == SECTION));
    let Some(section) = matching.next() else {
        return if required {
            Err(format!("reserved {SECTION} section not found"))
        } else {
            Ok((None, Report::skipped(mode, "missing-section")))
        };
    };
    if matching.next().is_some() {
        return Err(format!("multiple {SECTION} sections"));
    }
    if u16_at(data, 16)? != 2 {
        return Err("runtime symbol addresses require a fixed-address ET_EXEC kernel".into());
    }
    if section.kind != 1 || section.flags & 2 == 0 || section.size < 8 || section.addr % 8 != 0 {
        return Err(format!(
            "{SECTION} must be an allocated, aligned, file-backed reservation"
        ));
    }
    elf.validate_load_mapping(section)?;
    let symbols = elf.exports()?;
    if symbols.get(START) != Some(&section.addr)
        || symbols.get(END) != Some(&add(section.addr, section.size)?)
    {
        return Err(format!("{START}/{END} must exactly bound {SECTION}"));
    }
    let capacity = usize::try_from(section.size).map_err(|_| "symbol reservation is too large")?;
    let needed = symbols.keys().try_fold(8usize, |size, name| {
        size.checked_add(16)
            .and_then(|size| size.checked_add(name.len()))
            .ok_or("symbol payload size overflow")
    })?;
    if needed > capacity {
        return Err(format!(
            "{SECTION} reservation too small: need {needed} bytes, have {capacity}; enlarge the BSP reservation and relink"
        ));
    }
    let mut payload = Vec::with_capacity(capacity);
    payload.extend_from_slice(&(symbols.len() as u64).to_le_bytes());
    for (name, address) in &symbols {
        payload.extend_from_slice(&address.to_le_bytes());
        payload.extend_from_slice(&(name.len() as u64).to_le_bytes());
        payload.extend_from_slice(name.as_bytes());
    }
    let report = Report {
        mode,
        status: "injected",
        format: "scarlet-ksyms-v1",
        count: symbols.len(),
        payload_bytes: payload.len(),
        capacity_bytes: capacity,
    };
    // Clear the entire reservation so both first-time processing and reprocessing
    // produce identical bytes, including unused space. No layout/header changes.
    payload.resize(capacity, 0);
    Ok((Some((section.offset, payload)), report))
}

#[derive(Clone, Debug)]
struct Section {
    name: u32,
    kind: u32,
    flags: u64,
    addr: u64,
    offset: u64,
    size: u64,
    link: u32,
    entry_size: u64,
}
struct Elf<'a> {
    data: &'a [u8],
    class64: bool,
    sections: Vec<Section>,
    names: usize,
}
impl<'a> Elf<'a> {
    fn parse(data: &'a [u8]) -> Result<Self, String> {
        let class64 = match data.get(4) {
            Some(2) => true,
            Some(1) => false,
            _ => return Err("unsupported ELF class".into()),
        };
        if data.get(5) != Some(&1) || data.get(6) != Some(&1) || u32_at(data, 20)? != 1 {
            return Err("symbol processing supports ELF32/ELF64 little-endian version 1".into());
        }
        range(data, 0, if class64 { 64 } else { 52 })?;
        let (offset, stride, count, names) = if class64 {
            (
                u64_at(data, 40)?,
                u16_at(data, 58)? as u64,
                u16_at(data, 60)? as u64,
                u16_at(data, 62)? as usize,
            )
        } else {
            (
                u32_at(data, 32)? as u64,
                u16_at(data, 46)? as u64,
                u16_at(data, 48)? as u64,
                u16_at(data, 50)? as usize,
            )
        };
        if offset == 0 && count == 0 {
            return Ok(Self {
                data,
                class64,
                sections: Vec::new(),
                names: 0,
            });
        }
        if count == 0 || names == 0xffff {
            return Err("extended ELF section numbering is not supported".into());
        }
        if stride < if class64 { 64 } else { 40 } {
            return Err("invalid ELF section header size".into());
        }
        range(data, offset, mul(stride, count)?)?;
        let mut sections = Vec::new();
        for index in 0..count {
            let at = add(offset, mul(stride, index)?)?;
            let header = range(data, at, stride)?;
            let section = if class64 {
                Section {
                    name: u32_at(header, 0)?,
                    kind: u32_at(header, 4)?,
                    flags: u64_at(header, 8)?,
                    addr: u64_at(header, 16)?,
                    offset: u64_at(header, 24)?,
                    size: u64_at(header, 32)?,
                    link: u32_at(header, 40)?,
                    entry_size: u64_at(header, 56)?,
                }
            } else {
                Section {
                    name: u32_at(header, 0)?,
                    kind: u32_at(header, 4)?,
                    flags: u32_at(header, 8)? as u64,
                    addr: u32_at(header, 12)? as u64,
                    offset: u32_at(header, 16)? as u64,
                    size: u32_at(header, 20)? as u64,
                    link: u32_at(header, 24)?,
                    entry_size: u32_at(header, 36)? as u64,
                }
            };
            if section.kind != 8 {
                range(data, section.offset, section.size)?;
            }
            sections.push(section);
        }
        if sections.get(names).is_none_or(|s| s.kind != 3) {
            return Err("invalid ELF section-name string table".into());
        }
        let elf = Self {
            data,
            class64,
            sections,
            names,
        };
        for section in &elf.sections {
            elf.section_name(section)?;
        }
        Ok(elf)
    }
    fn section_name(&self, section: &Section) -> Result<&str, String> {
        let names = &self.sections[self.names];
        string(
            range(self.data, names.offset, names.size)?,
            section.name as usize,
        )
    }
    fn validate_load_mapping(&self, section: &Section) -> Result<(), String> {
        let (offset, stride, count) = if self.class64 {
            (
                u64_at(self.data, 32)?,
                u16_at(self.data, 54)? as u64,
                u16_at(self.data, 56)? as u64,
            )
        } else {
            (
                u32_at(self.data, 28)? as u64,
                u16_at(self.data, 42)? as u64,
                u16_at(self.data, 44)? as u64,
            )
        };
        if count == 0xffff || stride < if self.class64 { 56 } else { 32 } {
            return Err("invalid ELF program header table".into());
        }
        range(self.data, offset, mul(stride, count)?)?;
        for index in 0..count {
            let header = range(self.data, add(offset, mul(stride, index)?)?, stride)?;
            if u32_at(header, 0)? != 1 {
                continue;
            }
            let (flags, file, addr, size, memory_size) = if self.class64 {
                (
                    u32_at(header, 4)?,
                    u64_at(header, 8)?,
                    u64_at(header, 16)?,
                    u64_at(header, 32)?,
                    u64_at(header, 40)?,
                )
            } else {
                (
                    u32_at(header, 24)?,
                    u32_at(header, 4)? as u64,
                    u32_at(header, 8)? as u64,
                    u32_at(header, 16)? as u64,
                    u32_at(header, 20)? as u64,
                )
            };
            if flags & 4 != 0
                && size <= memory_size
                && section.addr >= addr
                && add(section.addr, section.size)? <= add(addr, size)?
                && add(file, section.addr - addr)? == section.offset
            {
                range(self.data, file, size)?;
                return Ok(());
            }
        }
        Err(format!(
            "{SECTION} is not fully mapped by a readable, file-backed PT_LOAD segment"
        ))
    }
    fn exports(&self) -> Result<BTreeMap<String, u64>, String> {
        let mut exports = BTreeMap::new();
        let mut tables = 0;
        for table in self.sections.iter().filter(|s| s.kind == 2) {
            tables += 1;
            let symbol_size = if self.class64 { 24 } else { 16 };
            if table.entry_size < symbol_size || table.size % table.entry_size != 0 {
                return Err("invalid ELF symbol table size".into());
            }
            let strings = self
                .sections
                .get(table.link as usize)
                .filter(|s| s.kind == 3)
                .ok_or("invalid ELF symbol string table")?;
            let names = range(self.data, strings.offset, strings.size)?;
            for index in 0..table.size / table.entry_size {
                let entry = range(
                    self.data,
                    add(table.offset, mul(index, table.entry_size)?)?,
                    table.entry_size,
                )?;
                let (name, info, section, address) = if self.class64 {
                    (
                        u32_at(entry, 0)?,
                        entry[4],
                        u16_at(entry, 6)?,
                        u64_at(entry, 8)?,
                    )
                } else {
                    (
                        u32_at(entry, 0)?,
                        entry[12],
                        u16_at(entry, 14)?,
                        u32_at(entry, 4)? as u64,
                    )
                };
                if !matches!(info >> 4, 1 | 2)
                    || !matches!(info & 15, 0..=2)
                    || section == 0
                    || section == 0xfff2
                {
                    continue;
                }
                if section == 0xffff {
                    return Err("extended ELF symbol section indexes are not supported".into());
                }
                if section != 0xfff1 {
                    let target = self
                        .sections
                        .get(section as usize)
                        .ok_or("invalid symbol section index")?;
                    if target.flags & 2 == 0 {
                        continue;
                    }
                }
                let name = string(names, name as usize)?;
                if name.is_empty() {
                    continue;
                }
                if let Some(previous) = exports.insert(name.to_string(), address)
                    && previous != address
                {
                    return Err(format!("conflicting addresses for kernel symbol {name}"));
                }
            }
        }
        if tables == 0 {
            return Err("kernel ELF has no .symtab; process symbols before stripping".into());
        }
        Ok(exports)
    }
}
fn add(a: u64, b: u64) -> Result<u64, String> {
    a.checked_add(b).ok_or_else(|| "ELF offset overflow".into())
}
fn mul(a: u64, b: u64) -> Result<u64, String> {
    a.checked_mul(b)
        .ok_or_else(|| "ELF table size overflow".into())
}
fn range(data: &[u8], offset: u64, size: u64) -> Result<&[u8], String> {
    let end = add(offset, size)?;
    let start = usize::try_from(offset).map_err(|_| "ELF offset exceeds host address space")?;
    let end = usize::try_from(end).map_err(|_| "ELF range exceeds host address space")?;
    data.get(start..end)
        .ok_or_else(|| "ELF range is outside the file".into())
}
fn u16_at(data: &[u8], offset: u64) -> Result<u16, String> {
    Ok(u16::from_le_bytes(
        range(data, offset, 2)?.try_into().unwrap(),
    ))
}
fn u32_at(data: &[u8], offset: u64) -> Result<u32, String> {
    Ok(u32::from_le_bytes(
        range(data, offset, 4)?.try_into().unwrap(),
    ))
}
fn u64_at(data: &[u8], offset: u64) -> Result<u64, String> {
    Ok(u64::from_le_bytes(
        range(data, offset, 8)?.try_into().unwrap(),
    ))
}
fn string(data: &[u8], offset: usize) -> Result<&str, String> {
    let tail = data
        .get(offset..)
        .ok_or("ELF string offset outside table")?;
    let end = tail
        .iter()
        .position(|b| *b == 0)
        .ok_or("unterminated ELF string")?;
    std::str::from_utf8(&tail[..end]).map_err(|_| "ELF symbol/section name is not UTF-8".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn put16(b: &mut [u8], at: usize, n: u16) {
        b[at..at + 2].copy_from_slice(&n.to_le_bytes());
    }
    fn put32(b: &mut [u8], at: usize, n: u32) {
        b[at..at + 4].copy_from_slice(&n.to_le_bytes());
    }
    fn put64(b: &mut [u8], at: usize, n: u64) {
        b[at..at + 8].copy_from_slice(&n.to_le_bytes());
    }
    fn name(strings: &mut Vec<u8>, value: &str) -> u32 {
        let at = strings.len() as u32;
        strings.extend_from_slice(value.as_bytes());
        strings.push(0);
        at
    }
    // A fixed-address executable with a text segment, reserved runtime table,
    // names/strings and both global and deliberately ineligible symbols.
    fn fixture(wide: bool, capacity: usize) -> Vec<u8> {
        let base = if wide {
            0xffff_ffff_8000_0000u64
        } else {
            0x8000_0000
        };
        let mut shnames = vec![0];
        let names = ["", ".text", SECTION, ".shstrtab", ".strtab", ".symtab"]
            .map(|n| name(&mut shnames, n));
        let mut strings = vec![0];
        let specs = [
            ("alpha", 0x12, 1, base + 4),
            ("zeta", 0x22, 1, base + 8),
            ("local", 0x02, 1, base + 12),
            ("undefined", 0x12, 0, 0),
            ("debug", 0x11, 3, 0),
            (START, 0x10, 2, base + 0x100),
            (END, 0x10, 2, base + 0x100 + capacity as u64),
            ("constant", 0x10, 0xfff1, 42),
        ];
        let symbol_names = specs.map(|(n, _, _, _)| name(&mut strings, n));
        let shnames_at = 0x300 + capacity;
        let strings_at = shnames_at + shnames.len();
        let symbols_at = (strings_at + strings.len() + 7) & !7;
        let symsize = if wide { 24 } else { 16 };
        let headers_at = (symbols_at + (specs.len() + 1) * symsize + 7) & !7;
        let shsize = if wide { 64 } else { 40 };
        let mut b = vec![0; headers_at + 6 * shsize];
        b[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', if wide { 2 } else { 1 }, 1, 1]);
        put16(&mut b, 16, 2);
        put16(&mut b, 18, if wide { 183 } else { 243 });
        put32(&mut b, 20, 1);
        if wide {
            put64(&mut b, 24, base);
            put64(&mut b, 32, 64);
            put64(&mut b, 40, headers_at as u64);
            put16(&mut b, 52, 64);
            put16(&mut b, 54, 56);
            put16(&mut b, 56, 1);
            put16(&mut b, 58, 64);
            put16(&mut b, 60, 6);
            put16(&mut b, 62, 3);
            put32(&mut b, 64, 1);
            put32(&mut b, 68, 5);
            put64(&mut b, 72, 0x200);
            put64(&mut b, 80, base);
            put64(&mut b, 96, (0x100 + capacity) as u64);
            put64(&mut b, 104, (0x100 + capacity) as u64);
        } else {
            put32(&mut b, 24, base as u32);
            put32(&mut b, 28, 52);
            put32(&mut b, 32, headers_at as u32);
            put16(&mut b, 40, 52);
            put16(&mut b, 42, 32);
            put16(&mut b, 44, 1);
            put16(&mut b, 46, 40);
            put16(&mut b, 48, 6);
            put16(&mut b, 50, 3);
            put32(&mut b, 52, 1);
            put32(&mut b, 56, 0x200);
            put32(&mut b, 60, base as u32);
            put32(&mut b, 68, (0x100 + capacity) as u32);
            put32(&mut b, 72, (0x100 + capacity) as u32);
            put32(&mut b, 76, 5);
        }
        b[shnames_at..shnames_at + shnames.len()].copy_from_slice(&shnames);
        b[strings_at..strings_at + strings.len()].copy_from_slice(&strings);
        for (index, (_, info, section, address)) in specs.iter().enumerate() {
            let at = symbols_at + (index + 1) * symsize;
            put32(&mut b, at, symbol_names[index]);
            if wide {
                b[at + 4] = *info;
                put16(&mut b, at + 6, *section);
                put64(&mut b, at + 8, *address);
            } else {
                put32(&mut b, at + 4, *address as u32);
                b[at + 12] = *info;
                put16(&mut b, at + 14, *section);
            }
        }
        let sections = [
            (0, 0, 0, 0, 0, 0, 0),
            (1, 6, base, 0x200, 32, 0, 0),
            (1, 2, base + 0x100, 0x300, capacity as u64, 0, 0),
            (3, 0, 0, shnames_at as u64, shnames.len() as u64, 0, 0),
            (3, 0, 0, strings_at as u64, strings.len() as u64, 0, 0),
            (
                2,
                0,
                0,
                symbols_at as u64,
                ((specs.len() + 1) * symsize) as u64,
                4,
                symsize as u64,
            ),
        ];
        for (i, (kind, flags, addr, offset, size, link, entry)) in sections.iter().enumerate() {
            let at = headers_at + i * shsize;
            put32(&mut b, at, names[i]);
            put32(&mut b, at + 4, *kind);
            if wide {
                put64(&mut b, at + 8, *flags);
                put64(&mut b, at + 16, *addr);
                put64(&mut b, at + 24, *offset);
                put64(&mut b, at + 32, *size);
                put32(&mut b, at + 40, *link);
                put64(&mut b, at + 56, *entry);
            } else {
                put32(&mut b, at + 8, *flags as u32);
                put32(&mut b, at + 12, *addr as u32);
                put32(&mut b, at + 16, *offset as u32);
                put32(&mut b, at + 20, *size as u32);
                put32(&mut b, at + 24, *link);
                put32(&mut b, at + 36, *entry as u32);
            }
        }
        b
    }
    fn decode(bytes: &[u8]) -> BTreeMap<String, u64> {
        let mut result = BTreeMap::new();
        let mut offset = 8;
        for _ in 0..u64::from_le_bytes(bytes[..8].try_into().unwrap()) {
            let addr = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
            let size =
                u64::from_le_bytes(bytes[offset + 8..offset + 16].try_into().unwrap()) as usize;
            offset += 16;
            result.insert(
                String::from_utf8(bytes[offset..offset + size].to_vec()).unwrap(),
                addr,
            );
            offset += size;
        }
        result
    }
    #[test]
    fn elf32_and_elf64_match_runtime_format_and_preserve_layout() {
        for wide in [false, true] {
            let original = fixture(wide, 1024);
            let (patch, report) = prepare(&original, Mode::Required).unwrap();
            let (offset, payload) = patch.unwrap();
            assert_eq!(offset, 0x300);
            assert_eq!(report.count, 5);
            let decoded = decode(&payload);
            let base = if wide {
                0xffff_ffff_8000_0000
            } else {
                0x8000_0000
            };
            assert_eq!(decoded["alpha"], base + 4);
            assert_eq!(decoded["zeta"], base + 8);
            assert_eq!(decoded["constant"], 42);
            assert!(!decoded.contains_key("local"));
            assert!(!decoded.contains_key("undefined"));
            assert!(!decoded.contains_key("debug"));
            assert!(payload[report.payload_bytes..].iter().all(|b| *b == 0));
            let mut processed = original.clone();
            processed[0x300..0x700].copy_from_slice(&payload);
            assert_eq!(original[..0x300], processed[..0x300]);
            assert_eq!(original[0x700..], processed[0x700..]);
            let (again, _) = prepare(&processed, Mode::Required).unwrap();
            assert_eq!(again.unwrap().1, payload);
        }
    }
    #[test]
    fn fails_closed_for_capacity_missing_symbols_bounds_and_unmapped_sections() {
        assert!(
            prepare(&fixture(true, 32), Mode::Required)
                .unwrap_err()
                .contains("reservation too small")
        );
        let mut missing = fixture(true, 1024);
        let shoff = u64_at(&missing, 40).unwrap() as usize;
        put32(&mut missing, shoff + 5 * 64 + 4, 1);
        assert!(
            prepare(&missing, Mode::Required)
                .unwrap_err()
                .contains("no .symtab")
        );
        let mut unmapped = fixture(true, 1024);
        put64(&mut unmapped, 96, 32);
        assert!(
            prepare(&unmapped, Mode::Required)
                .unwrap_err()
                .contains("PT_LOAD")
        );
        let mut bounds = fixture(true, 1024);
        let elf = Elf::parse(&bounds).unwrap();
        let sym = elf.sections[5].offset as usize;
        put64(&mut bounds, sym + 6 * 24 + 8, 123);
        assert!(
            prepare(&bounds, Mode::Required)
                .unwrap_err()
                .contains("exactly bound")
        );
    }
    #[test]
    fn auto_skips_only_absent_formats_or_sections_and_corrupt_elf_is_an_error() {
        assert_eq!(
            prepare(b"host executable", Mode::Auto).unwrap().1.status,
            "not-elf"
        );
        assert!(prepare(b"host executable", Mode::Required).is_err());
        let mut data = fixture(true, 1024);
        let shoff = u64_at(&data, 40).unwrap() as usize;
        put32(&mut data, shoff + 2 * 64, 0);
        assert_eq!(
            prepare(&data, Mode::Auto).unwrap().1.status,
            "missing-section"
        );
        assert!(prepare(&data, Mode::Required).is_err());
        assert!(prepare(b"\x7fELF", Mode::Auto).is_err());
        let mut wrong_endian = fixture(false, 1024);
        wrong_endian[5] = 2;
        assert!(prepare(&wrong_endian, Mode::Auto).is_err());
        let mut overflow = fixture(true, 1024);
        put64(&mut overflow, 40, u64::MAX);
        assert!(prepare(&overflow, Mode::Required).is_err());
    }
}
