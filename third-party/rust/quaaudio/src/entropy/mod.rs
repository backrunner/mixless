//! Cleanroom Entropy Coding & Solid Compression:
//! - Public-domain 32-bit Multi-Context rANS (Jarek Duda, 2009/2013)
//! - Optimal Sub-band Golomb-Rice Quotient/Remainder Bitplane Split
//! - Sliding-Window Solid LZ77 with Repeat-Stride Offset Cache + Multi-Stream rANS

pub mod lz_solid;
pub mod rans;
