//! Optional Workbench density encoder. Counts are recorded dispositions,
//! not verified truth. Missing files skip their branch, while an explicit
//! presence projection distinguishes a present empty file. No path, text,
//! timestamp, project/session ID, memory grant or learning input crosses.
use harw_native_model::{Cancellation,Engine,Error,VerifiedPackage};

pub const WORKBENCH_DENSITY_INTERFACE_V1:&[u8]=
    b"harwness.local-workbench-density/v1:WorkbenchDensityInput->WorkbenchDensityEmbeddings;factory/v1:VerifiedPackage->WorkbenchDensityCpu";
const MAGIC:&[u8;8]=b"HWWBEN01";
const WIDTH:usize=8;
const PRESENCE_END:usize=3*WIDTH;
const PINS_END:usize=PRESENCE_END+5*WIDTH;
const HYPOTHESES_END:usize=PINS_END+4*WIDTH;
const COUNT:usize=HYPOTHESES_END+25*WIDTH;

#[derive(Clone,Copy,PartialEq,Eq)]
pub struct WorkbenchDensityInput {
    presence:[bool;2],
    pins:[u16;4],
    hypotheses:[u16;3],
}
impl WorkbenchDensityInput {
    /// Source masks are manifest/hypotheses. Pin counts are total,
    /// annotated, timed, untimed. Hypotheses are testing/confirmed/rejected.
    /// No source at all is not an anonymous zero-valued Workbench.
    pub fn new(presence:[bool;2],pins:[u16;4],hypotheses:[u16;3])->Option<Self> {
        if !presence[0] && !presence[1] { return None; }
        if (!presence[0] && pins!=[0;4]) || (!presence[1] && hypotheses!=[0;3]) { return None; }
        let total=u32::from(pins[0]);
        if pins[1]>pins[0] || u32::from(pins[2])+u32::from(pins[3])!=total
            || total+hypotheses.iter().map(|&v|u32::from(v)).sum::<u32>()>256 {
            return None;
        }
        Some(Self {presence,pins,hypotheses})
    }
}
pub struct WorkbenchDensityCpu { weights:[f32;COUNT] }
#[derive(Clone,PartialEq)]
pub struct WorkbenchDensityEmbeddings {
    presence:[f64;WIDTH],pins:[f64;WIDTH],hypotheses:[f64;WIDTH],fused:[f64;WIDTH],
}
impl WorkbenchDensityEmbeddings {
    pub fn presence(&self)->&[f64;WIDTH] { &self.presence }
    pub fn pins(&self)->&[f64;WIDTH] { &self.pins }
    pub fn hypotheses(&self)->&[f64;WIDTH] { &self.hypotheses }
    pub fn fused(&self)->&[f64;WIDTH] { &self.fused }
}
pub fn workbench_density_cpu_v1_factory(package:VerifiedPackage<'_>)->Result<WorkbenchDensityCpu,Error> {
    if package.interface()!=WORKBENCH_DENSITY_INTERFACE_V1 { return Err(Error::PackageMismatch); }
    WorkbenchDensityCpu::decode(package.weights())
}
impl WorkbenchDensityCpu {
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
impl Engine for WorkbenchDensityCpu {
    type Request=WorkbenchDensityInput;
    type Response=WorkbenchDensityEmbeddings;
    fn infer(&self,input:Self::Request,cancel:&Cancellation)->Result<Self::Response,Error> {
        live(cancel)?;
        let presence=layer(&self.weights[..PRESENCE_END],input.presence.map(|b|if b {1.} else {0.}));
        live(cancel)?;
        let pins=if input.presence[0] { layer(&self.weights[PRESENCE_END..PINS_END],input.pins.map(count)) }
            else { [0.;WIDTH] };
        live(cancel)?;
        let hypotheses=if input.presence[1] { layer(&self.weights[PINS_END..HYPOTHESES_END],input.hypotheses.map(count)) }
            else { [0.;WIDTH] };
        live(cancel)?;
        let mut joint=[0.;24];
        joint[..8].copy_from_slice(&presence);joint[8..16].copy_from_slice(&pins);
        joint[16..].copy_from_slice(&hypotheses);
        let fused=layer(&self.weights[HYPOTHESES_END..],joint);
        if presence.iter().chain(&pins).chain(&hypotheses).chain(&fused).any(|x|!x.is_finite()) { return Err(Error::Unavailable); }
        live(cancel)?;
        Ok(WorkbenchDensityEmbeddings{presence,pins,hypotheses,fused})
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
        w[1]=1.;w[2]=2.;w[PRESENCE_END]=1.;w[PRESENCE_END+1]=2.;
        w[PINS_END]=2.;w[PINS_END+2]=3.;
        w[HYPOTHESES_END+1]=1.;w[HYPOTHESES_END+9]=1.;w[HYPOTHESES_END+17]=1.;
        let mut bytes=MAGIC.to_vec();for x in w { bytes.extend_from_slice(&x.to_le_bytes()); }
        assert_eq!(bytes.len(),1192);
        let scope=ContentDigest::of(b"synthetic Workbench fixture");
        let pin=PackagePin{interface:ContentDigest::of(WORKBENCH_DENSITY_INTERFACE_V1),weights:ContentDigest::of(&bytes)};
        let model=NativeModel::<WorkbenchDensityCpu>::default();
        model.start(pin,WORKBENCH_DENSITY_INTERFACE_V1,&bytes,scope,workbench_density_cpu_v1_factory).unwrap();
        let input=WorkbenchDensityInput::new([true,true],[1,1,1,0],[0,1,0]).unwrap();
        let output=model.infer_pinned(scope,pin,input).unwrap();
        assert_eq!(output.presence()[0],3.);
        assert!((output.pins()[0]-(1.+2.*2f64.ln())).abs()<1e-12);
        assert!((output.hypotheses()[0]-(2.+3.*2f64.ln())).abs()<1e-12);
        assert!((output.fused()[0]-(6.+5.*2f64.ln())).abs()<1e-12);
        let missing=WorkbenchDensityInput::new([false,true],[0;4],[0;3]).unwrap();
        let empty=WorkbenchDensityInput::new([true,true],[0;4],[0;3]).unwrap();
        assert_eq!(*model.infer_pinned(scope,pin,missing).unwrap().pins(),[0.;8]);
        assert_eq!(model.infer_pinned(scope,pin,empty).unwrap().pins()[0],1.);
        assert!(matches!(model.infer_pinned_cancellable(scope,pin,input,||true),Err(Error::Cancelled)));
        model.stop().unwrap();
        assert!(WorkbenchDensityCpu::decode(&bytes[..bytes.len()-1]).is_err());
    }
    #[test]
    fn empty_and_missing_have_distinct_masks_and_invalid_counts_refuse() {
        assert!(WorkbenchDensityInput::new([false,false],[0;4],[0;3]).is_none());
        assert!(WorkbenchDensityInput::new([true,false],[0;4],[0;3]).is_some());
        assert!(WorkbenchDensityInput::new([true,false],[0;4],[1,0,0]).is_none());
        assert!(WorkbenchDensityInput::new([false,true],[1,0,1,0],[0;3]).is_none());
        assert!(WorkbenchDensityInput::new([true,true],[1,2,1,0],[0;3]).is_none());
        assert!(WorkbenchDensityInput::new([true,true],[1,1,0,0],[0;3]).is_none());
        assert!(WorkbenchDensityInput::new([true,true],[256,0,256,0],[1,0,0]).is_none());
    }
}
