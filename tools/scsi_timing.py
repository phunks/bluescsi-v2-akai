#!/usr/bin/env python3
"""Measure active-low asynchronous narrow SCSI handshakes in PulseView captures.

Examples (channels in bit order, starting at D0):
  python3 tools/scsi_timing.py capture.sr
  python3 tools/scsi_timing.py capture.sr --channels req,ack,bsy,cd,io,msg,sel,atn
  python3 tools/scsi_timing.py edges.csv --channels -,ack,req --rate 12000000

CSV: time in seconds, D0, D1, ... (0/1), optional header. With --samples
the first column is a sample number. Use '-' for unused channels. No inversion
in the exporter. Assumes BlueSCSI initiator and sampler target, not disk mode.
"""

import argparse
import configparser
import csv
import math
import re
import zipfile
from collections import Counter, defaultdict


def sr_info(archive):
    meta = configparser.ConfigParser(interpolation=None)
    meta.read_string(archive.read('metadata').decode())
    device = meta['device 1']
    match = re.fullmatch(r'([\d.]+)\s*([kmg]?)hz', device['samplerate'].lower())
    if not match:
        raise ValueError('unsupported samplerate: ' + device['samplerate'])
    rate = float(match[1]) * 1000 ** ' kmg'.index(match[2] or ' ')
    width = int(device['unitsize'])
    base = device['capturefile']
    parts = {int(m[1]): name for name in archive.namelist()
             if (m := re.fullmatch(re.escape(base) + r'-(\d+)', name))}
    if not parts and base in archive.namelist():
        return rate, width, [base]
    if not parts or sorted(parts) != list(range(1, len(parts) + 1)):
        raise ValueError('missing logic chunks')
    return rate, width, [parts[i] for i in sorted(parts)]


def sr_edges(archive, width, parts, mask):
    if width < 1 or mask.bit_length() > width * 8:
        raise ValueError('channel map exceeds capture width')
    previous = None
    offset = 0
    for name in parts:
        with archive.open(name) as stream:
            while block := stream.read(width * 65536):
                if len(block) % width:
                    raise ValueError('partial logic sample')
                values = block if width == 1 else (
                    int.from_bytes(block[i:i + width], 'little')
                    for i in range(0, len(block), width))
                for tick, value in enumerate(values, offset):
                    value &= mask
                    if value != previous:
                        yield tick, value
                        previous = value
                offset += len(block) // width


def csv_edges(stream, bits, scale):
    previous = None
    last = None
    header = True
    for line, row in enumerate(csv.reader(stream), 1):
        if not row or row[0].lstrip().startswith((';', '#')):
            continue
        try:
            tick = round(float(row[0]) * scale)
        except ValueError:
            if not header:
                raise ValueError(f'bad timestamp at line {line}')
            header = False
            continue
        header = False
        if last is not None and tick < last:
            raise ValueError(f'time goes backwards at line {line}')
        last = tick
        value = 0
        for bit in bits:
            col = bit.bit_length()
            if col >= len(row) or row[col].strip() not in ('0', '1'):
                raise ValueError(f'expected digital 0/1 at line {line}, column {col + 1}')
            if row[col].strip() == '1':
                value |= bit
        if value != previous:
            yield tick, value
            previous = value


def channel_map(spec):
    names = spec.lower().split(',')
    bits = {}
    for i, name in enumerate(names):
        if name in ('-', 'sel', 'atn'):
            continue
        if name not in ('req', 'ack', 'bsy', 'cd', 'io', 'msg') or name in bits:
            raise ValueError('invalid or duplicate channel: ' + name)
        bits[name] = 1 << i
    if not {'req', 'ack'} <= bits.keys():
        raise ValueError('need req and ack')
    return bits


class Stats:
    def __init__(self):
        self.complete = self.invalid = self.ties = 0
        self.req_falls = 0
        self.req_period = Counter()
        self.req_gaps = Counter()
        self.tie_types = Counter()
        self.period = Counter()
        self.intervals = [Counter() for _ in range(4)]
        self.gaps = Counter()
        self.gap_examples = []


def analyze(edges, bits, gap_ticks):
    groups = defaultdict(Stats)
    req, ack = bits['req'], bits['ack']
    control = bits.get('cd', 0) | bits.get('msg', 0)
    busy, io = bits.get('bsy', 0), bits.get('io', 0)
    phase = state = None
    times = []
    for tick, value in edges:
        if value & busy or value & control != control:
            phase = None
            continue
        direction = ('IN' if not value & io else 'OUT') if io else 'mixed'
        stats = groups[direction]
        # Physical REQ/ACK levels: 11 -> 01 -> 00 -> 10 -> 11.
        current = (2 if value & req else 0) | (1 if value & ack else 0)
        if phase != direction:
            phase, state, times = direction, current, []
            last_req = None
            continue
        if current == state:
            continue
        old, state = state, current
        # A short ACK response can hide an intermediate bus state without
        # affecting either REQ falling edge. Measure REQ independently.
        if old & 2 and not current & 2:
            stats.req_falls += 1
            if last_req is not None:
                delta = tick - last_req
                hist = stats.req_gaps if delta >= gap_ticks else stats.req_period
                hist[delta] += 1
            last_req = tick
        if old ^ current == 3:
            # Two edges in one tick: order and possible missing pulses unknown.
            stats.ties += 1
            stats.tie_types[('REQ-/ACK-', 'REQ-/ACK+', 'REQ+/ACK-', 'REQ+/ACK+')[current]] += 1
            times = []
            continue
        if current != (2, 0, 3, 1)[old]:
            stats.invalid += 1
            times = []
            continue
        if current == 1:
            if len(times) == 4:
                period = tick - times[0]
                if period >= gap_ticks:
                    stats.gaps[period] += 1
                    if len(stats.gap_examples) < 5:
                        stats.gap_examples.append((times[0], period, stats.complete))
                else:
                    stats.period[period] += 1
                    for hist, start, end in zip(stats.intervals, times, times[1:] + [tick]):
                        hist[end - start] += 1
            times = [tick]
        elif times:
            times.append(tick)
            if current == 3:
                stats.complete += 1
    return groups


def mean(hist):
    return sum(t * n for t, n in hist.items()) / sum(hist.values())


def percentile(hist, fraction):
    rank = math.ceil(sum(hist.values()) * fraction)
    for tick, count in sorted(hist.items()):
        rank -= count
        if rank <= 0:
            return tick


def report(groups, rate):
    ns = 1e9 / rate
    print(f'{rate / 1e6:g} MHz, {ns:.2f} ns/tick; burst estimates exclude gaps and phase breaks')
    for phase, stats in groups.items():
        print(f'\n[{phase}] complete={stats.complete} burst_periods={sum(stats.period.values())} '
              f'simultaneous={stats.ties} invalid={stats.invalid} gaps={sum(stats.gaps.values())}')
        print(f'REQ-only: falls={stats.req_falls} burst_periods={sum(stats.req_period.values())} '
              f'gaps={sum(stats.req_gaps.values())} gap_period_ms={sum(t*n for t,n in stats.req_gaps.items()) * 1000 / rate:.3f}')
        if stats.req_period:
            hist = stats.req_period
            print(f'REQ-only period: mean={mean(hist)*ns:.1f} ns p50={percentile(hist,.5)*ns:.1f} ns '
                  f'p95={percentile(hist,.95)*ns:.1f} ns p99={percentile(hist,.99)*ns:.1f} ns')
            print(f'REQ-only burst: {rate / mean(hist) / 1024:.1f} KiB/s; '
                  f'within-phase incl. gaps: {rate / mean(hist + stats.req_gaps) / 1024:.1f} KiB/s')
        if stats.tie_types:
            print('Simultaneous (- fall, + rise):', dict(stats.tie_types))
        if stats.ties or stats.invalid:
            print('WARNING: four-edge subset below may be biased. REQ-only assumes no missed REQ pulses.')
        if not stats.period and not stats.gaps:
            continue
        print('Four-edge subset:')
        for tick, duration, count in stats.gap_examples:
            print(f'  long REQ period at {tick / rate:.6f}s: {duration * ns / 1000:.3f} us '
                  f'(after handshake #{count})')
        if not stats.period:
            continue
        print('ns                         mean       p50       p95       p99       max')
        labels = ['REQ fall -> ACK fall', 'ACK fall -> REQ rise',
                  'REQ rise -> ACK rise', 'ACK rise -> REQ fall', 'REQ period']
        for label, hist in zip(labels, stats.intervals + [stats.period]):
            values = [mean(hist), *(percentile(hist, p) for p in (.5, .95, .99)), max(hist)]
            print(f'{label:21}' + ''.join(f'{x * ns:10.1f}' for x in values))
        period = mean(stats.period)
        initiator = mean(stats.intervals[0]) + mean(stats.intervals[2])
        print(f'Burst: {rate / period / 1024:.1f} KiB/s; '
              f'initiator ACK intervals {100 * initiator / period:.1f}%, '
              f'target REQ intervals {100 * (period - initiator) / period:.1f}%')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('capture')
    parser.add_argument('--channels', default='req,ack', help='D0,D1,... (default: req,ack)')
    parser.add_argument('--rate', type=float, help='CSV sample rate in Hz')
    parser.add_argument('--samples', action='store_true', help='CSV first column is sample index')
    parser.add_argument('--gap-us', type=float, default=10, help='long REQ period threshold (default 10 us)')
    args = parser.parse_args()
    try:
        bits = channel_map(args.channels)
        if not math.isfinite(args.gap_us) or args.gap_us <= 0:
            parser.error('gap threshold must be positive')
        if 'cd' not in bits:
            print('WARNING: no C/D; control phases may be included.')
        if args.capture.lower().endswith('.sr'):
            with zipfile.ZipFile(args.capture) as archive:
                rate, width, parts = sr_info(archive)
                if rate <= 0:
                    parser.error('invalid samplerate')
                edges = sr_edges(archive, width, parts, sum(bits.values()))
                groups = analyze(edges, bits, args.gap_us * rate / 1e6)
        else:
            rate = args.rate
            if not rate or not math.isfinite(rate) or rate <= 0:
                parser.error('CSV needs --rate in Hz')
            with open(args.capture, encoding='utf-8-sig', newline='') as stream:
                edges = csv_edges(stream, bits.values(), 1 if args.samples else rate)
                groups = analyze(edges, bits, args.gap_us * rate / 1e6)
        report(groups, rate)
        if not any(s.req_period for s in groups.values()):
            parser.error('no usable burst periods; check wiring, channel order, rate and --gap-us')
    except (OSError, ValueError, KeyError, configparser.Error, zipfile.BadZipFile, csv.Error) as exc:
        parser.error(str(exc))


if __name__ == '__main__':
    main()
