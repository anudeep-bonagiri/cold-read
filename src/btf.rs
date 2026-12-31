//! The kernel's own description of its types (BTF): where each field of a struct is.

use std::collections::HashMap;

use anyhow::{Context, Result, bail, ensure};

#[derive(Debug, Clone)]
struct Member {
    name: String,
    kind: u32,
    bits: u32,
}

#[derive(Debug, Clone)]
enum Type {
    Sized(u32),
    Pointer,
    Array { of: u32, count: u32 },
    Struct { size: u32, members: Vec<Member> },
    Same(u32),
    Other,
}

pub struct Btf {
    types: Vec<Type>,
    named: HashMap<String, u32>,
}

impl Btf {
    pub fn parse(raw: &[u8]) -> Result<Self> {
        let word = |at: usize| -> Result<u32> { Ok(u32::from_le_bytes(raw.get(at..at + 4).context("BTF ends too early")?.try_into()?)) };
        ensure!(raw.len() > 24 && raw[..2] == [0x9f, 0xeb], "this is not BTF");
        let header = word(4)? as usize;
        let (types_at, types_length) = (header + word(8)? as usize, word(12)? as usize);
        let (names_at, names_length) = (header + word(16)? as usize, word(20)? as usize);
        let names = raw.get(names_at..names_at + names_length).context("BTF's names end too early")?;
        let name = |at: u32| -> String {
            let rest = names.get(at as usize..).unwrap_or(&[]);
            String::from_utf8_lossy(&rest[..rest.iter().position(|b| *b == 0).unwrap_or(0)]).into_owned()
        };
        let (mut types, mut named) = (vec![Type::Other], HashMap::new());
        let (mut at, end) = (types_at, types_at + types_length);
        while at < end {
            let (called, info, size) = (word(at)?, word(at + 4)?, word(at + 8)?);
            let (count, kind, flag) = ((info & 0xffff) as usize, info >> 24 & 0x1f, info >> 31 != 0);
            at += 12;
            let (made, more) = match kind {
                1 => (Type::Sized(size), 4),
                2 => (Type::Pointer, 0),
                3 => (Type::Array { of: word(at)?, count: word(at + 8)? }, 12),
                4 | 5 => {
                    let members = (0..count)
                        .map(|i| {
                            let place = word(at + i * 12 + 8)?;
                            Ok(Member { name: name(word(at + i * 12)?), kind: word(at + i * 12 + 4)?, bits: if flag { place & 0xff_ffff } else { place } })
                        })
                        .collect::<Result<_>>()?;
                    (Type::Struct { size, members }, count * 12)
                }
                6 => (Type::Sized(size), count * 8),
                7 | 12 => (Type::Other, 0),
                8..=11 | 18 => (Type::Same(size), 0),
                13 => (Type::Other, count * 8),
                14 => (Type::Same(size), 4),
                15 => (Type::Sized(size), count * 12),
                16 => (Type::Sized(size), 0),
                17 => (Type::Same(size), 4),
                19 => (Type::Sized(size), count * 12),
                other => bail!("BTF has a kind of type this does not know: {other}"),
            };
            at += more;
            if kind == 4 || kind == 5 {
                named.entry(name(called)).or_insert(types.len() as u32);
            }
            types.push(made);
        }
        Ok(Self { types, named })
    }

    fn real(&self, mut id: u32) -> (u32, &Type) {
        for _ in 0..32 {
            match self.types.get(id as usize) {
                Some(Type::Same(next)) => id = *next,
                Some(found) => return (id, found),
                None => break,
            }
        }
        (0, &Type::Other)
    }

    fn size_of(&self, id: u32) -> u64 {
        self.size_within(id, 16)
    }

    fn size_within(&self, id: u32, deep: u32) -> u64 {
        match self.real(id).1 {
            Type::Sized(size) | Type::Struct { size, .. } => u64::from(*size),
            Type::Pointer => 8,
            Type::Array { of, count } if deep > 0 => self.size_within(*of, deep - 1).saturating_mul(u64::from(*count)),
            _ => 0,
        }
    }

    pub fn size(&self, of: &str) -> Result<u64> {
        Ok(self.size_of(*self.named.get(of).with_context(|| format!("no struct {of} in the kernel's types"))?))
    }

    fn find(&self, within: u32, name: &str, deep: u32) -> Option<(u32, u32)> {
        let Type::Struct { members, .. } = self.real(within).1 else { return None };
        members.iter().find(|m| m.name == name).map(|m| (m.bits, m.kind)).or_else(|| {
            let mut unnamed = members.iter().filter(|m| deep > 0 && m.name.is_empty());
            unnamed.find_map(|m| self.find(m.kind, name, deep - 1).map(|(bits, kind)| (m.bits.wrapping_add(bits), kind)))
        })
    }

    /// Where `path` (such as `f_path.dentry`) is in `struct of`, in bytes, and its size.
    pub fn field(&self, of: &str, path: &str) -> Result<(u64, u64)> {
        let mut within = *self.named.get(of).with_context(|| format!("no struct {of} in the kernel's types"))?;
        let mut bits = 0u32;
        for name in path.split('.') {
            let (more, kind) = self.find(within, name, 16).with_context(|| format!("struct {of} has no field {path} in this kernel"))?;
            bits = bits.wrapping_add(more);
            within = kind;
        }
        ensure!(bits % 8 == 0, "{of}.{path} is a bit field");
        Ok((u64::from(bits / 8), self.size_of(within)))
    }
}
