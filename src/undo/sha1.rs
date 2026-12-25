//! SHA-1, only to name contents the way git does. It isn't used for anything that has to be secure

/// Git's name for a file with this content
pub fn blob_id(content: &[u8]) -> String {
    let head = format!("blob {}\0", content.len());
    let mut sha = Sha1::new();
    sha.update(head.as_bytes());
    sha.update(content);
    sha.finish()
}

struct Sha1 {
    state: [u32; 5],
    /// Not yet a whole block
    rest: Vec<u8>,
    len: u64,
}

impl Sha1 {
    fn new() -> Self {
        Self {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0],
            rest: Vec::with_capacity(128),
            len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len += data.len() as u64;
        if !self.rest.is_empty() {
            let missing = (64 - self.rest.len()).min(data.len());
            self.rest.extend_from_slice(&data[..missing]);
            data = &data[missing..];
            if self.rest.len() < 64 {
                return;
            }
            let block = std::mem::take(&mut self.rest);
            self.block(&block);
        }
        let (blocks, rest) = data.as_chunks::<64>();
        for block in blocks {
            self.block(block);
        }
        self.rest.extend_from_slice(rest);
    }

    fn block(&mut self, block: &[u8]) {
        let mut w = [0u32; 80];
        for (word, bytes) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..20 => ((b & c) | (!b & d), 0x5a827999),
                20..40 => (b ^ c ^ d, 0x6ed9eba1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6_u32),
            };
            let next = a.rotate_left(5).wrapping_add(f).wrapping_add(e);
            let next = next.wrapping_add(k).wrapping_add(*word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, next);
        }
        for (sum, x) in self.state.iter_mut().zip([a, b, c, d, e]) {
            *sum = sum.wrapping_add(x);
        }
    }

    fn finish(mut self) -> String {
        let bits = self.len * 8;
        let mut end = std::mem::take(&mut self.rest);
        end.push(0x80);
        while end.len() % 64 != 56 {
            end.push(0);
        }
        end.extend_from_slice(&bits.to_be_bytes());
        for block in end.chunks(64) {
            self.block(block);
        }
        self.state
            .iter()
            .map(|word| format!("{word:08x}"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha1(data: &[u8], piece: usize) -> String {
        let mut sha = Sha1::new();
        for data in data.chunks(piece) {
            sha.update(data);
        }
        sha.finish()
    }

    #[test]
    fn the_known_answers() {
        let long = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let million = vec![b'a'; 1_000_000];
        for piece in [1, 7, 63, 64, 65, 1000] {
            assert_eq!(
                sha1(b"abc", piece),
                "a9993e364706816aba3e25717850c26c9cd0d89d"
            );
            assert_eq!(sha1(b"", piece), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
            assert_eq!(
                sha1(long, piece),
                "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
            );
            assert_eq!(
                sha1(&million, piece),
                "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
            );
        }
        // `git hash-object` of an empty file, and of "hello\n"
        assert_eq!(blob_id(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(
            blob_id(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }
}
