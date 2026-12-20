import io
import unittest
import zipfile

from scsi_timing import analyze, channel_map, csv_edges, sr_edges, sr_info


class TimingTest(unittest.TestCase):
    def test_sr_chunks_and_phases(self):
        bits = channel_map('req,ack,bsy,cd,io,msg,sel,atn')
        cycle = bytes([2] * 2 + [0] * 3 + [1] + [3] * 6)
        data = bytes([3]) + cycle * 3
        raw = bytes(v | 40 for v in data) + bytes([63]) + bytes(v | 56 for v in data)
        with zipfile.ZipFile(io.BytesIO(), 'w') as archive:
            archive.writestr('metadata', '[device 1]\nsamplerate=12 MHz\nunitsize=1\ncapturefile=logic-1')
            archive.writestr('logic-1-2', raw[5:])
            archive.writestr('logic-1-1', raw[:5])
            rate, width, parts = sr_info(archive)
            self.assertEqual(rate, 12000000)
            groups = analyze(sr_edges(archive, width, parts, sum(bits.values())), bits, 120)
        self.assertEqual(set(groups), {'IN', 'OUT'})
        for stats in groups.values():
            self.assertEqual(stats.complete, 3)
            self.assertEqual(stats.period, {12: 2})
            self.assertEqual(stats.intervals, [{2: 2}, {3: 2}, {1: 2}, {6: 2}])

    def test_csv_gaps_and_ambiguous_edges(self):
        bits = channel_map('ack,req')
        stream = io.StringIO('Time,D0,D1\n0,1,1\n1,1,0\n3,0,0\n5,0,1\n6,1,1\n'
                             '201,1,0\n202,0,1\n203,1,1\n204,0,1\n')
        stats = analyze(csv_edges(stream, bits.values(), 1), bits, 120)['mixed']
        self.assertEqual(stats.gaps, {200: 1})
        self.assertEqual(stats.ties, 1)
        self.assertEqual(stats.invalid, 1)
        self.assertFalse(stats.period)

    def test_req_only_survives_coincident_ack_and_resets_at_phase_break(self):
        bits = channel_map('req,ack,cd')
        edges = [(0, 7), (1, 6), (3, 5), (4, 7), (13, 6), (15, 5), (16, 7),
                 (133, 6), (135, 5), (136, 7), (137, 3), (140, 7), (145, 6)]
        stats = analyze(edges, bits, 120)['mixed']
        self.assertEqual(stats.req_falls, 4)
        self.assertEqual(stats.req_period, {12: 1})
        self.assertEqual(stats.req_gaps, {120: 1})
        self.assertEqual(stats.tie_types, {'REQ+/ACK-': 3})
        self.assertFalse(stats.period)
