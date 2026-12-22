"""Scene sampling is deterministic, spread out and keyframe-snapped."""
import unittest

from encbench import sampler


class SamplerTest(unittest.TestCase):
    def test_same_inputs_same_scenes_and_seed_changes_them(self):
        a = sampler.pick_scene_starts(7200, 6, 8, seed=1)
        self.assertEqual(a, sampler.pick_scene_starts(7200, 6, 8, seed=1))
        self.assertNotEqual(a, sampler.pick_scene_starts(7200, 6, 8, seed=2))
        # Pinned: a change to the sampler must be a deliberate one, because it
        # changes which scenes every earlier result was measured on.
        self.assertEqual([round(x) for x in a], [485, 2398, 2689, 3605, 5537, 5912])

    def test_scenes_skip_the_edges_and_never_overlap(self):
        for duration in (60, 600, 7200, 12345.6):
            starts = sampler.pick_scene_starts(duration, 6, 8, seed=3)
            self.assertEqual(len(starts), 6)
            self.assertGreaterEqual(starts[0], duration * 0.05)
            self.assertLessEqual(starts[-1] + 8, duration * 0.95 + 1e-9)
            for a, b in zip(starts, starts[1:]):
                self.assertGreaterEqual(b - a, 8)

    def test_one_scene_per_slice_of_the_runtime(self):
        starts = sampler.pick_scene_starts(6000, 6, 8, seed=1)
        width = (6000 * 0.9) / 6
        for i, s in enumerate(starts):
            self.assertTrue(300 + i * width <= s < 300 + (i + 1) * width)

    def test_short_titles_get_fewer_scenes_or_none(self):
        self.assertEqual(sampler.pick_scene_starts(5, 6, 8), [])
        self.assertEqual(sampler.pick_scene_starts(8.5, 6, 8), [0.25])
        self.assertEqual(len(sampler.pick_scene_starts(30, 6, 8, seed=1)), 3)

    def test_snaps_forward_to_a_whole_second_after_a_keyframe(self):
        self.assertEqual(sampler.snap_to_keyframe(100.2, [98.0, 103.5, 110.0], 5000), 104)
        self.assertEqual(sampler.snap_to_keyframe(100.2, [104.0], 5000), 104)
        self.assertEqual(sampler.snap_to_keyframe(100.6, [], 5000), 101)
        self.assertEqual(sampler.snap_to_keyframe(100.2, [103.5], 102.9), 102)

    def test_sample_scenes_drops_a_scene_that_snapped_onto_its_neighbour(self):
        calls = []

        def keyframes(t):
            calls.append(t)
            return [1000.0, 1950.0]  # sparse keyframes: neighbours snap together

        starts = sampler.sample_scenes(2000, 4, 8, 1, keyframes)
        self.assertEqual(starts, [1000, 1950])
        self.assertEqual(len(calls), 4)


if __name__ == "__main__":
    unittest.main()
