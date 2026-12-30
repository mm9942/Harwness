import math
import struct
import unittest
from diary_density_cpu import COUNT, encode, evaluate, decode

class DiaryDensityTest(unittest.TestCase):
    def setUp(self):
        w=[0.]*COUNT
        for i,v in [(2,2),(50+1,3),(184+3,4),(233,1),(241,1),(249,1)]:
            w[i]=v
        self.data=encode(w)
        self.sample=(2,[1,0,1,0],[[0,0,1,0],[0]*4,[0]*4,[0]*4],[0,0,1,0,0])

    def test_exact_branches(self):
        self.assertEqual(len(self.data),1736)
        for out,n in zip(evaluate(self.data,*self.sample),(2,3,4,9)):
            self.assertAlmostEqual(out[0],n*math.log(2))
            self.assertEqual(out[1:],(0,)*7)

    def test_missing_and_disconnected_are_not_zero(self):
        for inputs in [(0,[0]*4,[[0]*4]*4,[0]*5),
            (3,[2,1,0,0],[[1,0,0,0],[0,1,0,0],[0]*4,[0]*4],[2,0,0,0,0])]:
            with self.assertRaises(ValueError):
                evaluate(self.data,*inputs)

    def test_malformed_weights(self):
        for data in (self.data[:-1],b"badmagic"+self.data[8:],
                     self.data[:8]+struct.pack("<f",float("nan"))+self.data[12:]):
            with self.assertRaises(ValueError):
                decode(data)
if __name__=="__main__":
    unittest.main()
