//! Optional Dream-specific local neural encoder over one anonymous bounded
//! feedback cohort. Independent coverage and five FactType branches plus
//! fusion; no fact text, truth labels, learning or publication authority.
use harw_memory::routing::mounted_facts::DreamFeedbackFeatures;
use harw_native_model::{Cancellation,Engine,Error,VerifiedPackage};

pub const DREAM_FEEDBACK_INTERFACE_V1:&[u8]=
    b"harwness.local-dream-feedback/v1:DreamFeedbackFeatures->DreamFeedbackEmbeddings;factory/v1:VerifiedPackage->DreamFeedbackCpu";
const MAGIC:&[u8;8]=b"HWDREAM1";
const WIDTH:usize=8;
const COVERAGE_END:usize=9*WIDTH;
const CATEGORY_SIZE:usize=7*WIDTH;
const FUSION_START:usize=COVERAGE_END+5*CATEGORY_SIZE;
const COUNT:usize=FUSION_START+49*WIDTH;

pub struct DreamFeedbackCpu { weights:[f32;COUNT] }

#[derive(Clone,PartialEq)]
pub struct DreamFeedbackEmbeddings {
    coverage:[f64;WIDTH],
    categories:[[f64;WIDTH];5],
    fused:[f64;WIDTH],
}
impl DreamFeedbackEmbeddings {
    pub fn coverage(&self)->&[f64;WIDTH] { &self.coverage }
    /// Exact category order Fact, Decision, Preference, Pitfall, Reference.
    pub fn categories(&self)->&[[f64;WIDTH];5] { &self.categories }
    pub fn fused(&self)->&[f64;WIDTH] { &self.fused }
}

pub fn dream_feedback_cpu_v1_factory(package:VerifiedPackage<'_>)->Result<DreamFeedbackCpu,Error> {
    if package.interface()!=DREAM_FEEDBACK_INTERFACE_V1 { return Err(Error::PackageMismatch); }
    DreamFeedbackCpu::decode(package.weights())
}
impl DreamFeedbackCpu {
    fn decode(bytes:&[u8])->Result<Self,Error> {
        if bytes.len()!=MAGIC.len()+COUNT*4 || !bytes.starts_with(MAGIC) { return Err(Error::PackageMismatch); }
        let mut weights=[0.0;COUNT];
        for (out,chunk) in weights.iter_mut().zip(bytes[MAGIC.len()..].chunks_exact(4)) {
            let raw=<[u8;4]>::try_from(chunk).map_err(|_|Error::PackageMismatch)?;
            *out=f32::from_le_bytes(raw);
            if !out.is_finite() || out.abs()>10_000.0 { return Err(Error::PackageMismatch); }
        }
        Ok(Self { weights })
    }
}
fn count(value:u64)->f64 { (value as f64).ln_1p() }

fn project(input:&DreamFeedbackFeatures)->([f64;8],[[f64;6];5]) {
    let mut coverage=[0.0;8];
    coverage[0]=if input.file_present() { 1. } else { 0. };
    for (out,value) in coverage[1..].iter_mut().zip(input.coverage()) { *out=count(*value); }
    let categories=(*input.categories()).map(|row|row.map(count));
    (coverage,categories)
}

fn layer<const N:usize>(weights:&[f32],input:[f64;N])->[f64;WIDTH] {
    std::array::from_fn(|j| {
        let row=&weights[j*(N+1)..(j+1)*(N+1)];
        let mut value=f64::from(row[0]);
        for (a,x) in row[1..].iter().zip(input) { value+=f64::from(*a)*x; }
        value.max(0.)
    })
}
fn check(cancel:&Cancellation)->Result<(),Error> {
    if cancel.requested() { Err(Error::Cancelled) } else { Ok(()) }
}
impl Engine for DreamFeedbackCpu {
    type Request=DreamFeedbackFeatures;
    type Response=DreamFeedbackEmbeddings;
    fn infer(&self,input:Self::Request,cancel:&Cancellation)->Result<Self::Response,Error> {
        check(cancel)?;
        let (cov,rows)=project(&input);
        let coverage=layer(&self.weights[..COVERAGE_END],cov);
        let mut categories=[[0.;WIDTH];5];
        for (i,(output,row)) in categories.iter_mut().zip(rows).enumerate() {
            check(cancel)?;
            let start=COVERAGE_END+i*CATEGORY_SIZE;
            *output=layer(&self.weights[start..start+CATEGORY_SIZE],row);
        }
        check(cancel)?;
        let mut joint=[0.;6*WIDTH];
        joint[..WIDTH].copy_from_slice(&coverage);
        for (i,row) in categories.iter().enumerate() {
            joint[(i+1)*WIDTH..(i+2)*WIDTH].copy_from_slice(row);
        }
        let fused=layer(&self.weights[FUSION_START..],joint);
        if coverage.iter().chain(categories.iter().flatten()).chain(&fused).any(|x|!x.is_finite()) {
            return Err(Error::Unavailable);
        }
        check(cancel)?;
        Ok(DreamFeedbackEmbeddings { coverage,categories,fused })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_digest::ContentDigest;
    use harw_native_model::{NativeModel,PackagePin};

    fn fixture()->(Vec<u8>,DreamFeedbackFeatures) {
        let mut w=[0.0_f32;COUNT];
        w[0]=1.;w[1]=2.;
        w[COVERAGE_END+2]=2.;w[COVERAGE_END+CATEGORY_SIZE+2]=3.;
        w[FUSION_START+1]=1.;w[FUSION_START+9]=1.;w[FUSION_START+17]=1.;
        let mut bytes=MAGIC.to_vec();
        for x in w { bytes.extend_from_slice(&x.to_le_bytes()); }
        let input=DreamFeedbackFeatures::new(true,[3,2,1,0,0,0,1],
            [[1,1,0,0,0,0],[1,2,0,1,0,1],[0;6],[0;6],[0;6]]).unwrap();
        (bytes,input)
    }
    #[test]
    fn actual_verified_factory_and_exact_independent_branches() {
        let (bytes,input)=fixture();
        assert_eq!(bytes.len(),2984);
        let scope=ContentDigest::of(b"synthetic dream feature fixture");
        let pin=PackagePin { interface:ContentDigest::of(DREAM_FEEDBACK_INTERFACE_V1),
            weights:ContentDigest::of(&bytes) };
        let model=NativeModel::<DreamFeedbackCpu>::default();
        model.start(pin,DREAM_FEEDBACK_INTERFACE_V1,&bytes,scope,dream_feedback_cpu_v1_factory).unwrap();
        let out=model.infer_pinned(scope,pin,input.clone()).unwrap();
        assert_eq!(*out.coverage(),[3.,0.,0.,0.,0.,0.,0.,0.]);
        assert!((out.categories()[0][0]-2.*2f64.ln()).abs()<1e-12);
        assert!((out.categories()[1][0]-3.*3f64.ln()).abs()<1e-12);
        assert_eq!(out.categories()[2..],[[0.;8];3]);
        assert!((out.fused()[0]-(3.+2.*2f64.ln()+3.*3f64.ln())).abs()<1e-12);
        assert!(matches!(model.infer_pinned_cancellable(scope,pin,input,||true),Err(Error::Cancelled)));
        model.stop().unwrap();
        let wrong=b"harwness.local-memory-features/v1";
        let wrong_pin=PackagePin { interface:ContentDigest::of(wrong),..pin };
        assert_eq!(model.start(wrong_pin,wrong,&bytes,scope,dream_feedback_cpu_v1_factory),Err(Error::PackageMismatch));
    }
    #[test]
    fn absent_empty_unknown_and_large_counts_are_distinct() {
        let (bytes,_)=fixture();
        let model=DreamFeedbackCpu::decode(&bytes).unwrap();
        let z=[[0;6];5];
        let absent=DreamFeedbackFeatures::new(false,[0;7],z).unwrap();
        let empty=DreamFeedbackFeatures::new(true,[0;7],z).unwrap();
        assert_eq!(model.infer(absent,&Cancellation::default()).unwrap().coverage()[0],1.);
        assert_eq!(model.infer(empty,&Cancellation::default()).unwrap().coverage()[0],3.);
        let unknown=DreamFeedbackFeatures::new(true,[1,0,0,0,0,1,0],z).unwrap();
        assert!((project(&unknown).0[6]-2f64.ln()).abs()<1e-12);
        let huge=DreamFeedbackFeatures::new(true,[1,1,0,0,0,0,0],
            [[1,u64::MAX,u64::MAX,u64::MAX,u64::MAX,u64::MAX],[0;6],[0;6],[0;6],[0;6]]).unwrap();
        let (c,r)=project(&huge);
        assert!(c.iter().chain(r.iter().flatten()).all(|x|x.is_finite()) && r[0][1]>40.);
        assert!(DreamFeedbackFeatures::new(false,[1,1,0,0,0,0,0],z).is_none());
        assert!(DreamFeedbackFeatures::new(true,[1,1,0,0,0,0,0],z).is_none());
        assert!(DreamFeedbackCpu::decode(&bytes[..bytes.len()-1]).is_err());
    }
}
