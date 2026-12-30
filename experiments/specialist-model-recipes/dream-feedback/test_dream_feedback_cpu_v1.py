import math
import struct
import unittest
from dream_feedback_cpu_v1 import COUNT, MAGIC, encode, decode, project, embed

ZERO=(0,0,0,0,0,0)
COV=(3,2,1,0,0,0,1)
ROWS=((1,1,0,0,0,0),(1,2,0,1,0,1),ZERO,ZERO,ZERO)

def fixture():
    w=[0.]*COUNT
    w[0]=1.;w[1]=2.
    w[72+2]=2.
    w[128+2]=3.
    w[352+1]=1.;w[352+9]=1.;w[352+17]=1.
    return encode(w)

class DreamFeedbackTest(unittest.TestCase):
    def test_exact_independent_branches_and_fusion(self):
        pack=fixture()
        coverage,categories,fused=embed(pack,True,COV,ROWS)
        self.assertEqual(len(pack),2984)
        self.assertEqual(coverage,(3.,0.,0.,0.,0.,0.,0.,0.))
        self.assertAlmostEqual(categories[0][0],2*math.log(2),places=12)
        self.assertAlmostEqual(categories[1][0],3*math.log(3),places=12)
        self.assertEqual(categories[2:],((0.,)*8,)*3)
        self.assertAlmostEqual(fused[0],3+2*math.log(2)+3*math.log(3),places=12)

    def test_file_missing_is_not_observed_empty_or_unavailable(self):
        z=(0,)*7; cats=(ZERO,)*5
        a,_,_=embed(fixture(),False,z,cats)
        b,_,_=embed(fixture(),True,z,cats)
        unknown,_=project(True,(1,0,0,0,0,1,0),cats)
        self.assertEqual((a[0],b[0]),(1.,3.))
        self.assertEqual(unknown[6],math.log(2))

    def test_inconsistent_cohort_is_refused(self):
        for present,cov,rows in [
            (False,COV,ROWS),(True,(4,2,1,0,0,0,1),ROWS),
            (True,(257,2,255,0,0,0,0),ROWS),
            (True,(3,1,2,0,0,0,0),ROWS),
            (True,COV,((0,1,0,0,0,0),ROWS[1],ZERO,ZERO,ZERO)),
            (True,COV,(ROWS[0],(1,0,0,0,0,0),ZERO,ZERO,ZERO)),
            (True,(3,2,1,0,0,0,2),ROWS)]:
            with self.subTest(present=present,cov=cov,rows=rows):
                with self.assertRaises(ValueError): project(present,cov,rows)

    def test_large_counts_stay_finite(self):
        huge=(1,(1<<64)-1,(1<<64)-1,(1<<64)-1,(1<<64)-1,(1<<64)-1)
        cov,rows=project(True,(1,1,0,0,0,0,0),(huge,ZERO,ZERO,ZERO,ZERO))
        self.assertTrue(all(math.isfinite(x) for x in cov+sum(rows,())))
        self.assertGreater(rows[0][1],40)

    def test_malformed_packages(self):
        pack=fixture()
        for bad in [pack[:-1],b'HWMEM001'+pack[8:],MAGIC+struct.pack('<f',float('nan'))+pack[12:],
                    MAGIC+struct.pack('<f',10001.)+pack[12:]]:
            with self.assertRaises(ValueError): decode(bad)
        with self.assertRaises(ValueError): encode([0.]*(COUNT-1))

if __name__=="__main__":
    unittest.main()
