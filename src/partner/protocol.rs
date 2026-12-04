// Wire format for the partner link (UDP, port PORT).
// Layout: b"RAEC", version u8, kind u8, then little-endian fields.

pub const PORT: u16 = 3242;
pub const SAMPLES: usize = 480;

#[derive(Debug, Clone, PartialEq)]
pub enum Packet {
    Hello { id: u64, name: String, paired_with: Option<u64> },
    PairRequest { id: u64, name: String },
    PairAccept { id: u64 },
    Unpair { id: u64 },
    Audio { id: u64, seq: u32, samples: [i16; SAMPLES] },
}

const MAGIC: &[u8; 4] = b"RAEC";
const VERSION: u8 = 1;
const MAX_NAME: usize = 64;

fn put_name(buf: &mut Vec<u8>, name: &str) {
    // Cut at a char boundary so the stored name stays valid UTF-8.
    let mut end = name.len().min(MAX_NAME);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    buf.push(end as u8);
    buf.extend_from_slice(&name.as_bytes()[..end]);
}

pub fn encode(p: &Packet, buf: &mut Vec<u8>) {
    buf.clear();
    buf.extend_from_slice(MAGIC);
    buf.push(VERSION);
    match p {
        Packet::Hello { id, name, paired_with } => {
            buf.push(0);
            buf.extend_from_slice(&id.to_le_bytes());
            put_name(buf, name);
            match paired_with {
                Some(peer) => {
                    buf.push(1);
                    buf.extend_from_slice(&peer.to_le_bytes());
                }
                None => buf.push(0),
            }
        }
        Packet::PairRequest { id, name } => {
            buf.push(1);
            buf.extend_from_slice(&id.to_le_bytes());
            put_name(buf, name);
        }
        Packet::PairAccept { id } => {
            buf.push(2);
            buf.extend_from_slice(&id.to_le_bytes());
        }
        Packet::Unpair { id } => {
            buf.push(3);
            buf.extend_from_slice(&id.to_le_bytes());
        }
        Packet::Audio { id, seq, samples } => {
            buf.push(4);
            buf.extend_from_slice(&id.to_le_bytes());
            buf.extend_from_slice(&seq.to_le_bytes());
            for s in samples {
                buf.extend_from_slice(&s.to_le_bytes());
            }
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn name(&mut self) -> Option<String> {
        let n = self.u8()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
}

pub fn decode(bytes: &[u8]) -> Option<Packet> {
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC || r.u8()? != VERSION {
        return None;
    }
    let kind = r.u8()?;
    let id = r.u64()?;
    let p = match kind {
        0 => {
            let name = r.name()?;
            let paired_with = match r.u8()? {
                0 => None,
                1 => Some(r.u64()?),
                _ => return None,
            };
            Packet::Hello { id, name, paired_with }
        }
        1 => Packet::PairRequest { id, name: r.name()? },
        2 => Packet::PairAccept { id },
        3 => Packet::Unpair { id },
        4 => {
            let seq = u32::from_le_bytes(r.take(4)?.try_into().ok()?);
            let raw = r.take(SAMPLES * 2)?;
            let mut samples = [0i16; SAMPLES];
            for (s, b) in samples.iter_mut().zip(raw.chunks_exact(2)) {
                *s = i16::from_le_bytes([b[0], b[1]]);
            }
            Packet::Audio { id, seq, samples }
        }
        _ => return None,
    };
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Vec<Packet> {
        let mut samples = [0i16; SAMPLES];
        for (i, s) in samples.iter_mut().enumerate() {
            *s = (i as i16).wrapping_mul(137);
        }
        vec![
            Packet::Hello { id: 1, name: "DESK-PC".into(), paired_with: None },
            Packet::Hello { id: 2, name: "Ana's PC".into(), paired_with: Some(u64::MAX) },
            Packet::PairRequest { id: 3, name: "x".into() },
            Packet::PairAccept { id: 4 },
            Packet::Unpair { id: 5 },
            Packet::Audio { id: 6, seq: 0xDEAD_BEEF, samples },
        ]
    }

    #[test]
    fn roundtrip_every_kind() {
        for p in all() {
            let mut buf = Vec::new();
            encode(&p, &mut buf);
            assert_eq!(decode(&buf), Some(p));
        }
    }

    #[test]
    fn rejects_bad_magic_version_and_short() {
        let mut buf = Vec::new();
        encode(&all()[5], &mut buf);
        let mut bad = buf.clone();
        bad[0] = b'X';
        assert_eq!(decode(&bad), None);
        let mut bad = buf.clone();
        bad[4] = 2;
        assert_eq!(decode(&bad), None);
        for n in 0..buf.len() {
            assert_eq!(decode(&buf[..n]), None, "truncated at {n}");
        }
        let mut hello = Vec::new();
        encode(&all()[0], &mut hello);
        hello[14] = 200; // name length past the end
        assert_eq!(decode(&hello), None);
        assert_eq!(decode(&[b'R', b'A', b'E', b'C', 1, 99]), None);
    }
}
