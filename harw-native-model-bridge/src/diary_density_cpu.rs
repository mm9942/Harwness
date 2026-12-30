//! Optional native Diary encoder. Its only inputs are validated anonymous
//! relative event aggregates. No source path, project, date, role, text,
//! read authority, outcome label or training operation is represented.
use harw_native_model::{Cancellation,Engine,Error,VerifiedPackage};

pub const DIARY_DENSITY_INTERFACE_V1:&[u8]=
    b"harwness.local-diary-density/v1:DiaryDensityInput->DiaryDensityEmbeddings;factory/v1:VerifiedPackage->DiaryDensityCpu";
const MAGIC:&[u8;8]=b"HWDARY01";
const WIDTH:usize=8;
const TRIGGER_END:usize=6*WIDTH;
const TRANSITION_END:usize=TRIGGER_END+17*WIDTH;
const GAP_END:usize=TRANSITION_END+6*WIDTH;
const COUNT:usize=GAP_END+25*WIDTH;

#[derive(Clone,Copy,PartialEq,Eq)]
pub struct DiaryDensityInput {
    rows:u16,triggers:[u16;4],transitions:[[u16;4];4],gaps:[u16;5],
}
impl DiaryDensityInput {
    /// Only a complete admitted nonempty day belongs here. Missing, denied
    /// and malformed cohorts are not an all-zero synthetic day.
    pub fn new(rows:u16,triggers:[u16;4],transitions:[[u16;4];4],gaps:[u16;5])->Option<Self> {
        if !(1..=256).contains(&rows) { return None; }
        let total=|values:&[u16]|values.iter().map(|&v|u32::from(v)).sum::<u32>();
        let edges=transitions.iter().map(|row|total(row)).sum::<u32>();
        if total(&triggers)!=u32::from(rows) || edges!=u32::from(rows-1)
            || total(&gaps)!=u32::from(rows-1) { return None; }
        for i in 0..4 {
            let ins=transitions.iter().map(|row|u32::from(row[i])).sum::<u32>();
            if ins>u32::from(triggers[i]) || total(&transitions[i])>u32::from(triggers[i]) { return None; }
        }
        // Every represented vertex must be connected to the same event
        // chain. Reject detached cycles disconnected from the start/end.
        let mut reached=0_u8;
        let first=triggers.iter().position(|&n|n>0)?;
        reached|=1<<first;
        for _ in 0..4 {
            for i in 0..4 {
                if reached&(1<<i)==0 { continue; }
                for j in 0..4 {
                    if transitions[i][j]!=0 || transitions[j][i]!=0 { reached|=1<<j; }
                }
            }
        }
        if triggers.iter().enumerate().any(|(i,&n)|n>0 && reached&(1<<i)==0) { return None; }
        Some(Self {rows,triggers,transitions,gaps})
    }
}
pub struct DiaryDensityCpu { weights:[f32;COUNT] }
#[derive(Clone,PartialEq)]
pub struct DiaryDensityEmbeddings {
    triggers:[f64;WIDTH],transitions:[f64;WIDTH],gaps:[f64;WIDTH],fused:[f64;WIDTH],
}
impl DiaryDensityEmbeddings {
    pub fn triggers(&self)->&[f64;WIDTH] { &self.triggers }
    pub fn transitions(&self)->&[f64;WIDTH] { &self.transitions }
    pub fn gaps(&self)->&[f64;WIDTH] { &self.gaps }
    pub fn fused(&self)->&[f64;WIDTH] { &self.fused }
}
pub fn diary_density_cpu_v1_factory(package:VerifiedPackage<'_>)->Result<DiaryDensityCpu,Error> {
    if package.interface()!=DIARY_DENSITY_INTERFACE_V1 { return Err(Error::PackageMismatch); }
    DiaryDensityCpu::decode(package.weights())
}
impl DiaryDensityCpu {
    fn decode(bytes:&[u8])->Result<Self,Error> {
        if bytes.len()!=MAGIC.len()+COUNT*4 || !bytes.starts_with(MAGIC) { return Err(Error::PackageMismatch); }
        let mut weights=[0.0;COUNT];
        for (out,chunk) in weights.iter_mut().zip(bytes[MAGIC.len()..].chunks_exact(4)) {
            *out=f32::from_le_bytes(<[u8;4]>::try_from(chunk).map_err(|_|Error::PackageMismatch)?);
            if !out.is_finite() || out.abs()>10_000.0 { return Err(Error::PackageMismatch); }
        }
        Ok(Self{weights})
    }
}
fn count(x:u16)->f64 { f64::from(x).ln_1p() }
fn layer<const N:usize>(w:&[f32],input:[f64;N])->[f64;WIDTH] {
    std::array::from_fn(|j| {
        let row=&w[j*(N+1)..(j+1)*(N+1)];
        (f64::from(row[0])+row[1..].iter().zip(input).map(|(a,x)|f64::from(*a)*x).sum::<f64>()).max(0.)
    })
}
fn live(cancel:&Cancellation)->Result<(),Error> {
    if cancel.requested() { Err(Error::Cancelled) } else { Ok(()) }
}
impl Engine for DiaryDensityCpu {
    type Request=DiaryDensityInput;
    type Response=DiaryDensityEmbeddings;
    fn infer(&self,input:Self::Request,cancel:&Cancellation)->Result<Self::Response,Error> {
        live(cancel)?;
        let mut trigger_input=[0.;5]; trigger_input[0]=count(input.rows);
        for (out,v) in trigger_input[1..].iter_mut().zip(input.triggers) { *out=count(v); }
        let triggers=layer(&self.weights[..TRIGGER_END],trigger_input);
        live(cancel)?;
        let transitions=layer(&self.weights[TRIGGER_END..TRANSITION_END],
            std::array::from_fn::<_,16,_>(|i|count(input.transitions[i/4][i%4])));
        live(cancel)?;
        let gaps=layer(&self.weights[TRANSITION_END..GAP_END],input.gaps.map(count));
        live(cancel)?;
        let mut joint=[0.;24];
        joint[..8].copy_from_slice(&triggers);joint[8..16].copy_from_slice(&transitions);
        joint[16..].copy_from_slice(&gaps);
        let fused=layer(&self.weights[GAP_END..],joint);
        if triggers.iter().chain(&transitions).chain(&gaps).chain(&fused).any(|x|!x.is_finite()) { return Err(Error::Unavailable); }
        live(cancel)?;
        Ok(DiaryDensityEmbeddings{triggers,transitions,gaps,fused})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_digest::ContentDigest;
    use harw_native_model::{NativeModel,PackagePin};
    #[test]
    fn exact_verified_factory_separate_strands_and_cancellation() {
        let mut w=[0.0_f32;COUNT];
        w[2]=2.;w[TRIGGER_END+3]=3.;w[TRANSITION_END+3]=4.;
        w[GAP_END+1]=1.;w[GAP_END+9]=1.;w[GAP_END+17]=1.;
        let mut bytes=MAGIC.to_vec();for x in w { bytes.extend_from_slice(&x.to_le_bytes()); }
        assert_eq!(bytes.len(),1736);
        let input=DiaryDensityInput::new(2,[1,0,1,0],[[0,0,1,0],[0;4],[0;4],[0;4]],[0,0,1,0,0]).unwrap();
        let scope=ContentDigest::of(b"synthetic diary fixture");
        let pin=PackagePin{interface:ContentDigest::of(DIARY_DENSITY_INTERFACE_V1),weights:ContentDigest::of(&bytes)};
        let model=NativeModel::<DiaryDensityCpu>::default();
        model.start(pin,DIARY_DENSITY_INTERFACE_V1,&bytes,scope,diary_density_cpu_v1_factory).unwrap();
        let result=model.infer_pinned(scope,pin,input).unwrap();
        assert!((result.triggers()[0]-2.*2f64.ln()).abs()<1e-12);
        assert!((result.transitions()[0]-3.*2f64.ln()).abs()<1e-12);
        assert!((result.gaps()[0]-4.*2f64.ln()).abs()<1e-12);
        assert!((result.fused()[0]-9.*2f64.ln()).abs()<1e-12);
        assert!(matches!(model.infer_pinned_cancellable(scope,pin,input,||true),Err(Error::Cancelled)));
        model.stop().unwrap();
        assert!(DiaryDensityCpu::decode(&bytes[..bytes.len()-1]).is_err());
    }
    #[test]
    fn rejects_missing_or_disconnected_or_impossible_counts() {
        assert!(DiaryDensityInput::new(0,[0;4],[[0;4];4],[0;5]).is_none());
        assert!(DiaryDensityInput::new(1,[1,0,0,0],[[0;4];4],[0;5]).is_some());
        assert!(DiaryDensityInput::new(3,[2,1,0,0],[[1,0,0,0],[0,1,0,0],[0;4],[0;4]],[2,0,0,0,0]).is_none());
        assert!(DiaryDensityInput::new(2,[1,1,0,0],[[0,2,0,0],[0;4],[0;4],[0;4]],[1,0,0,0,0]).is_none());
    }
}
