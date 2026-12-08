//! Framing of the worker protocol (libutil/serialise.hh): integers are u64
//! little-endian; a string is its length, its bytes, and zero padding to a
//! multiple of 8.

use std::io::{self, Read, Write};

pub const MAX_STRING: u64 = 64 << 20;
const MAX_LIST: u64 = 1 << 24;

pub fn write_u64(w: &mut impl Write, n: u64) -> io::Result<()> {
    w.write_all(&n.to_le_bytes())
}

pub fn write_bytes(w: &mut impl Write, s: &[u8]) -> io::Result<()> {
    write_u64(w, s.len() as u64)?;
    w.write_all(s)?;
    let pad = (8 - s.len() % 8) % 8;
    w.write_all(&[0u8; 8][..pad])
}

pub fn write_strs<S: AsRef<str>>(w: &mut impl Write, items: &[S]) -> io::Result<()> {
    write_u64(w, items.len() as u64)?;
    for s in items {
        write_bytes(w, s.as_ref().as_bytes())?;
    }
    Ok(())
}

fn bad(why: String) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("worker protocol: {why}"),
    )
}

pub fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

pub fn read_bool(r: &mut impl Read) -> io::Result<bool> {
    match read_u64(r)? {
        0 => Ok(false),
        1 => Ok(true),
        n => Err(bad(format!("{n} is not a boolean"))),
    }
}

pub fn read_bytes(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let len = read_u64(r)?;
    if len > MAX_STRING {
        return Err(bad(format!("string of {len} bytes")));
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf)?;
    let pad = ((8 - len % 8) % 8) as usize;
    let mut zeros = [0u8; 8];
    r.read_exact(&mut zeros[..pad])?;
    if zeros.iter().any(|&b| b != 0) {
        return Err(bad("non-zero padding".into()));
    }
    Ok(buf)
}

pub fn read_string(r: &mut impl Read) -> io::Result<String> {
    let b = read_bytes(r)?;
    Ok(String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into()))
}

pub fn read_strings(r: &mut impl Read) -> io::Result<Vec<String>> {
    let n = read_u64(r)?;
    if n > MAX_LIST {
        return Err(bad(format!("list of {n} strings")));
    }
    (0..n).map(|_| read_string(r)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_padded_to_eight() {
        let mut out = Vec::new();
        write_bytes(&mut out, b"hello").unwrap();
        assert_eq!(out.len(), 16);
        assert_eq!(&out[13..], &[0, 0, 0]);
        assert_eq!(read_string(&mut out.as_slice()).unwrap(), "hello");
    }

    #[test]
    fn an_aligned_string_has_no_padding() {
        let mut out = Vec::new();
        write_bytes(&mut out, b"12345678").unwrap();
        assert_eq!(out.len(), 16);
    }

    #[test]
    fn padding_must_be_zero() {
        let mut out = Vec::new();
        write_bytes(&mut out, b"a").unwrap();
        out[9] = 1;
        assert!(read_bytes(&mut out.as_slice()).is_err());
    }

    #[test]
    fn lists_round_trip() {
        let mut out = Vec::new();
        write_strs(&mut out, &["a", "bcd", ""]).unwrap();
        assert_eq!(read_strings(&mut out.as_slice()).unwrap(), ["a", "bcd", ""]);
    }
}
