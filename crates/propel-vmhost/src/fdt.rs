//! A flattened device tree (devicetree specification 0.4, version 17): how the kernel learns what
//! is in the VM. Only the writer, and only what one machine needs.

const BEGIN: u32 = 1;
const END: u32 = 2;
const PROP: u32 = 3;
const DONE: u32 = 9;
const MAGIC: u32 = 0xd00d_feed;
const HEADER: usize = 40;
/// The list of reserved memory: only its end, two empty words.
const RESERVED: usize = 16;

/// Builds a tree: nodes opened with [`Fdt::node`], their properties before their children.
#[derive(Debug, Default)]
pub struct Fdt {
    body: Vec<u8>,
    names: Vec<u8>,
}

impl Fdt {
    fn word(&mut self, v: u32) {
        self.body.extend(v.to_be_bytes());
    }

    fn padded(&mut self, b: &[u8]) {
        self.body.extend(b);
        self.body.resize(self.body.len().next_multiple_of(4), 0);
    }

    /// A node `name` with what `inside` puts into it.
    pub fn node(&mut self, name: &str, inside: impl FnOnce(&mut Fdt)) {
        self.word(BEGIN);
        self.padded(&[name.as_bytes(), &[0]].concat());
        inside(self);
        self.word(END);
    }

    pub fn bytes(&mut self, name: &str, v: &[u8]) {
        let key = [name.as_bytes(), &[0]].concat();
        let known = self.names.windows(key.len()).position(|w| w == key);
        let at = known.unwrap_or_else(|| {
            self.names.extend(&key);
            self.names.len() - key.len()
        });
        self.word(PROP);
        self.word(v.len() as u32);
        self.word(at as u32);
        self.padded(v);
    }

    /// A property that is only there.
    pub fn flag(&mut self, name: &str) {
        self.bytes(name, &[]);
    }

    /// One or more strings.
    pub fn strs(&mut self, name: &str, v: &[&str]) {
        let b: Vec<u8> = v.iter().flat_map(|s| [s.as_bytes(), &[0]].concat()).collect();
        self.bytes(name, &b);
    }

    pub fn cells(&mut self, name: &str, v: &[u32]) {
        let b: Vec<u8> = v.iter().flat_map(|c| c.to_be_bytes()).collect();
        self.bytes(name, &b);
    }

    /// `reg` of 64-bit addresses and sizes.
    pub fn reg(&mut self, v: &[u64]) {
        let b: Vec<u8> = v.iter().flat_map(|c| c.to_be_bytes()).collect();
        self.bytes("reg", &b);
    }

    /// The finished tree.
    pub fn finish(mut self) -> Vec<u8> {
        self.word(DONE);
        let body = HEADER + RESERVED;
        let names = body + self.body.len();
        let mut b = Vec::with_capacity(names + self.names.len());
        for v in [
            MAGIC,
            (names + self.names.len()) as u32,
            body as u32,
            names as u32,
            HEADER as u32,
            17, // this version, the oldest that reads it, the CPU it boots on
            16,
            0,
            self.names.len() as u32,
            self.body.len() as u32,
        ] {
            b.extend(v.to_be_bytes());
        }
        b.extend([0; RESERVED]);
        b.extend(self.body);
        b.extend(self.names);
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_byte_by_byte() {
        let mut f = Fdt::default();
        f.node("", |f| {
            f.strs("compatible", &["a", "bc"]);
            f.node("cpu@0", |f| {
                f.reg(&[1]);
                f.cells("compatible", &[7]);
                f.flag("on");
            });
        });
        let b = f.finish();
        let word = |o: usize| u32::from_be_bytes(b[o..o + 4].try_into().unwrap());
        let head: Vec<u32> = (0..10).map(|i| word(i * 4)).collect();
        let (body, names) = (56, 56 + word(36) as usize);
        assert_eq!(head[0], MAGIC);
        assert_eq!(head[1] as usize, b.len());
        assert_eq!(head[2..8], [56, names as u32, 40, 17, 16, 0]);
        assert_eq!(&b[40..56], &[0; 16]);
        // Each name once.
        assert_eq!(&b[names..], b"compatible\0reg\0on\0");
        let words: Vec<u32> = (body..names).step_by(4).map(word).collect();
        let text = |s: &[u8; 4]| u32::from_be_bytes(*s);
        assert_eq!(
            words,
            [
                [BEGIN, 0].as_slice(),
                &[PROP, 5, 0, text(b"a\0bc"), 0],
                &[BEGIN, text(b"cpu@"), text(b"0\0\0\0")],
                &[PROP, 8, 11, 0, 1],
                &[PROP, 4, 0, 7],
                &[PROP, 0, 15],
                &[END, END, DONE],
            ]
            .concat()
        );
    }
}
