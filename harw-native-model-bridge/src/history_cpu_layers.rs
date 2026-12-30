//! Numeric primitives for separately typed history encoders. No shared
//! weights, inference authority, source selection or learned permissions.
use harw_native_model::{Cancellation,Error};

pub(crate) const WIDTH:usize=8;
pub(crate) fn decode<const C:usize>(bytes:&[u8],magic:&[u8;8])->Result<[f32;C],Error> {
    if bytes.len()!=magic.len()+C*4 || !bytes.starts_with(magic) { return Err(Error::PackageMismatch); }
    let mut weights=[0.0;C];
    for (out,chunk) in weights.iter_mut().zip(bytes[8..].chunks_exact(4)) {
        *out=f32::from_le_bytes(<[u8;4]>::try_from(chunk).map_err(|_|Error::PackageMismatch)?);
        if !out.is_finite() || out.abs()>10_000.0 { return Err(Error::PackageMismatch); }
    }
    Ok(weights)
}
pub(crate) fn count(x:u16)->f64 { f64::from(x).ln_1p() }
pub(crate) fn flag(x:bool)->f64 { if x {1.} else {0.} }
pub(crate) fn sum(values:&[u16])->u32 { values.iter().map(|&x|u32::from(x)).sum() }
pub(crate) fn layer<const N:usize>(w:&[f32],input:[f64;N])->[f64;WIDTH] {
    std::array::from_fn(|j| {
        let row=&w[j*(N+1)..(j+1)*(N+1)];
        (f64::from(row[0])+row[1..].iter().zip(input).map(|(a,x)|f64::from(*a)*x).sum::<f64>()).max(0.)
    })
}
pub(crate) fn live(cancel:&Cancellation)->Result<(),Error> {
    if cancel.requested() { Err(Error::Cancelled) } else { Ok(()) }
}
pub(crate) fn fuse(w:&[f32],parts:[[f64;WIDTH];4],cancel:&Cancellation)->Result<[f64;WIDTH],Error> {
    live(cancel)?;
    let mut joint=[0.;4*WIDTH];
    for (index,part) in parts.iter().enumerate() { joint[index*WIDTH..(index+1)*WIDTH].copy_from_slice(part); }
    let result=layer(w,joint);
    if joint.iter().chain(&result).any(|x|!x.is_finite()) { return Err(Error::Unavailable); }
    live(cancel)?;
    Ok(result)
}
