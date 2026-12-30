import math
import unittest
from local_memory_cpu_v1 import COUNT, MAGIC, encode, embed, project


def weights():
    w = [0.0] * COUNT
    # Fact kind (decision), stored confidence and observed age mask.
    w[2], w[6], w[7] = 2., 4., 3.
    # Feedback observed status, plus a separate count path.
    w[72+9]=3.
    w[72+11+1]=1.
    # Context presence (observed zeros must not equal omitted context).
    w[160+4]=5.
    # Fuse only after the independent branches.
    w[200+1],w[200+9],w[200+17]=1.,1.,1.
    w[200+25+10]=1.
    return w


class MemoryCpuTests(unittest.TestCase):
    def test_exact_fact_context_and_feedback_paths(self):
        pack=encode(weights())
        self.assertEqual(len(pack),len(MAGIC)+COUNT*4)
        fact,feedback,context,fused=embed(pack,1,0.5,0,"observed",[1,0,0,0,0],[0,0,0])
        self.assertEqual(fact,[7,0,0,0,0,0,0,0])
        self.assertEqual(feedback[0],3)
        self.assertAlmostEqual(feedback[1],math.log(2),places=12)
        self.assertEqual(context,[5,0,0,0,0,0,0,0])
        self.assertEqual(fused[0],15)
        self.assertAlmostEqual(fused[1],math.log(2),places=12)

    def test_missing_is_not_zero_and_feedback_states_stay_distinct(self):
        a,b,c=project(1,0.5,None,"not_selected",None,None)
        self.assertEqual(a[6:], [0,0])
        self.assertEqual(c,[0,0,0,0])
        self.assertEqual(project(1,0.5,0,"observed",[1,0,0,0,0],[0,0,0])[0][6:], [1,0])
        self.assertEqual(project(1,0.5,0,"observed",[1,0,0,0,0],[0,0,0])[2],[0,0,0,1])
        states=["not_selected","file_missing","no_revision_row","observed","unavailable"]
        masks=[tuple(project(0,0.5,0,state,[1,0,0,0,0] if state=="observed" else None,None)[1][5:]) for state in states]
        self.assertEqual(len(set(masks)),5)
        fact,fb,ct,fused=embed(encode(weights()),1,0.5,None,"unavailable",None,None)
        self.assertEqual((fact[0],fb[0],ct[0],fused[0]),(4,0,0,4))

    def test_large_counts_stay_finite_without_integer_overflow(self):
        n=(1<<64)-1
        fact,fb,ct=project(0,0.5,n,"observed",[n,n,n,n,n],[(1<<32)-1]*3)
        self.assertTrue(all(math.isfinite(x) for x in fact+fb+ct))
        self.assertGreater(fact[-1],40)
        self.assertEqual(fb[:5],[math.log1p(n)]*5)

    def test_malformed_packs_and_inputs_refuse(self):
        w=weights()
        for bad in (float("nan"),float("inf"),10001):
            with self.assertRaises(ValueError):
                encode([bad]+w[1:])
        for bad in (encode(w)[:-1],encode(w)+b"x",b"BADMAGIC"+encode(w)[8:]):
            with self.assertRaises(ValueError):
                embed(bad,0,0.5,None,"not_selected",None,None)
        for args in [(5,0.5,None,"not_selected",None,None),(0,math.nan,None,"not_selected",None,None),
                     (0,0.5,-1,"not_selected",None,None),(0,0.5,None,"observed",[0]*5,None),
                     (0,0.5,None,"file_missing",[1,0,0,0,0],None),
                     (0,0.5,None,"unavailable",None,[0,0,1<<32])]:
            with self.assertRaises(ValueError):
                project(*args)


if __name__=="__main__":
    unittest.main()
