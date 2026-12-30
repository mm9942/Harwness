import math
import struct
import unittest
from command_cognition_v1 import *

class CommandCognitionTest(unittest.TestCase):
    def fixture(self):
        w = [0.] * COUNT
        w[1] = 2.
        w[CHANNEL_SIZE+2] = 3.
        for n in (1,9,17):
            w[CROSS_START+n]=1.
        w[CROSS_START+34]=5.
        w[HEAD_START+2*9+1]=1.
        w[HEAD_START+3*9]=5000.
        return decode(MAGIC+struct.pack(f"<{COUNT}f",*w))

    def test_numeric_reference_and_masks(self):
        z=[0.]*WIDTH
        row=infer(self.fixture(),[1,0,0,1,0,2],[0,2,1,1,0,0],1,z,z,z)
        self.assertEqual(row,[0.,0.,9.,None,0.,0.])
        self.assertEqual(infer(self.fixture(),[0]*6,[0]*6,0,z,z,z),[0.,0.,None,None,None,None])

    def test_temporal_missing_is_not_change(self):
        z=[0.]*WIDTH
        row=infer(self.fixture(),[1,0,1,0,0,0],[0]*6,0,z,z,z)
        self.assertIsNone(row[4])
        self.assertIsNotNone(row[1])

    def test_attempt_attribution_collision_is_expected_v1_boundary(self):
        # Same obligation/epoch. V1 deliberately keeps marginal counts,
        # not joint event attribution. No neural ranking can separate these.
        a = [(True, True, True), (False, False, False)]
        b = [(True, True, False), (False, False, True)]
        def marginal(attempts):
            return [sum(met for met,_,_ in attempts),sum(not met for met,_,_ in attempts),
                    sum(ok for _,ok,_ in attempts),sum(not ok for _,ok,_ in attempts),
                    sum(truncated for _,_,truncated in attempts),0]
        self.assertEqual(marginal(a),[1,1,1,1,1,0])
        self.assertEqual(marginal(a),marginal(b))
        self.assertNotEqual(sum(not met and truncated for met,_,truncated in a),
                            sum(not met and truncated for met,_,truncated in b))
        z=[0.]*WIDTH
        self.assertEqual(infer(self.fixture(),marginal(a),[0]*6,0,z,z,z),
                         infer(self.fixture(),marginal(b),[0]*6,0,z,z,z))

    def test_artifact_and_embedding_boundaries(self):
        self.assertEqual(COUNT,702)
        with self.assertRaises(ValueError):
            decode(b"HWCEV001"+bytes(COUNT*4))
        with self.assertRaises(ValueError):
            decode(MAGIC+struct.pack("<f",math.inf)+bytes((COUNT-1)*4))
        z=[0.]*WIDTH
        with self.assertRaises(ValueError):
            infer(self.fixture(),[0]*6,[0]*6,0,[math.nan]*WIDTH,z,z)

if __name__=="__main__":
    unittest.main()
