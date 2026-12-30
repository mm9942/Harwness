import math
import struct
import unittest
from history_density_reference import LAYOUTS, size, infer, decode

class HistoryReferenceTests(unittest.TestCase):
    def package(self, kind, edits=()):
        magic, _ = LAYOUTS[kind]
        values = [0.0] * size(kind)
        for i, v in edits:
            values[i] = v
        return magic + struct.pack("<" + "f"*len(values), *values)

    def test_sizes_and_cross_product_refusal(self):
        for kind, length in (("goal", 3176), ("plan", 5832), ("job", 4392)):
            self.assertEqual(len(self.package(kind)), length)
            self.assertEqual(len(decode(kind, self.package(kind))), size(kind))
            for other in LAYOUTS:
                if other != kind:
                    with self.assertRaises(ValueError):
                        decode(kind, self.package(other))
            with self.assertRaises(ValueError):
                decode(kind, self.package(kind, [(0, math.nan)]))

    def test_goal_four_distinct_layers(self):
        weights = [(1,1), (32+2,2), (152+1,3), (232+2,4)]
        weights += [(528+i,1) for i in (1,9,17,25)]
        coverage = [math.log(3),0,0]
        current = [0,1,0,0,0,0,math.log(2)] + [0]*7
        actions = [math.log(2),0,0,0,0,0,math.log(2),0,0]
        edges = [0,math.log(2)]+[0]*34
        _, fused = infer("goal", self.package("goal",weights), [coverage,current,actions,edges])
        self.assertAlmostEqual(fused[0],math.log(3)+2+7*math.log(2))
        with self.assertRaises(ValueError):
            infer("goal",self.package("goal"),[coverage,current,actions,None])

    def test_plan_and_job_missing_branch_does_not_run_bias(self):
        for kind, prior_idx in (("plan", 3), ("job", 3)):
            _, widths=LAYOUTS[kind]
            start=sum((n+1)*8 for n in widths[:prior_idx])
            package=self.package(kind,[(start,7)])
            data=[[0.0]*n for n in widths]
            real,_=infer(kind,package,data)
            self.assertEqual(real[prior_idx][0],7)
            data[prior_idx]=None
            omitted,_=infer(kind,package,data)
            self.assertEqual(omitted[prior_idx],(0.0,)*8)
            with self.assertRaises(InterruptedError):
                infer(kind,package,data,lambda:True)

if __name__=="__main__":
    unittest.main()
