import math
import struct
import unittest
from workbench_density_cpu import COUNT,encode,decode,evaluate

class WorkbenchDensityTest(unittest.TestCase):
    def setUp(self):
        w=[0.]*COUNT
        for i,v in [(1,1),(2,2),(24,1),(25,2),(64,2),(66,3),(97,1),(105,1),(113,1)]:
            w[i]=v
        self.data=encode(w)

    def test_exact_branches(self):
        self.assertEqual(len(self.data),1192)
        out=evaluate(self.data,[True,True],[1,1,1,0],[0,1,0])
        for branch,expected in zip(out,(3,1+2*math.log(2),2+3*math.log(2),6+5*math.log(2))):
            self.assertAlmostEqual(branch[0],expected)
            self.assertEqual(branch[1:],(0,)*7)

    def test_missing_skips_branch_but_present_empty_does_not(self):
        absent=evaluate(self.data,[False,True],[0]*4,[0]*3)
        empty=evaluate(self.data,[True,True],[0]*4,[0]*3)
        self.assertEqual(absent[1],(0,)*8)
        self.assertEqual(empty[1][0],1.)
        self.assertNotEqual(absent[0],empty[0])
        with self.assertRaises(ValueError):
            evaluate(self.data,[False,False],[0]*4,[0]*3)

    def test_invalid_counts_and_malformed_weights(self):
        for inputs in [([False,True],[1,0,1,0],[0]*3),([True,False],[0]*4,[1,0,0]),
                       ([True,True],[1,2,1,0],[0]*3),([True,True],[256,0,256,0],[1,0,0])]:
            with self.assertRaises(ValueError):
                evaluate(self.data,*inputs)
        for data in (self.data[:-1],b"badmagic"+self.data[8:],
                     self.data[:8]+struct.pack("<f",float("inf"))+self.data[12:]):
            with self.assertRaises(ValueError):
                decode(data)
if __name__=="__main__":
    unittest.main()
