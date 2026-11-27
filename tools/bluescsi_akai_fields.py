"""Decoded RAM-header offsets for the S2000/S3000XL settings probes.

Cross-checked against audiocontrol sampler-devices s3000xl.ts writers and
AKAISDS program_editor_bridge.py. Choices are conservative probe values, not
claims about the full range, firmware acceptance, or front-panel units.
"""

PERCENT = range(100)
BIPOLAR = range(-50, 51)
SWITCH = range(2)
NOTE = range(128)

PROGRAM = {
    "midi-program": (15, range(129)), "midi-channel-raw": (16, (*range(16), 255)),
    "polyphony": (17, range(32)), "priority": (18, range(4)),
    "program-note-low": (19, NOTE), "program-note-high": (20, NOTE),
    "output-raw": (22, (0, 255)), "stereo-level": (23, PERCENT),
    "program-pan": (24, BIPOLAR), "program-level": (25, PERCENT),
    "velocity-to-level": (26, BIPOLAR),
    "lfo2-rate": (29, PERCENT), "lfo2-depth": (30, PERCENT), "lfo2-delay": (31, PERCENT),
    "lfo1-rate": (33, PERCENT), "lfo1-depth": (34, PERCENT), "lfo1-delay": (35, PERCENT),
    "lfo1-wheel": (36, PERCENT), "lfo1-pressure": (37, PERCENT), "lfo1-velocity": (38, PERCENT),
    "bend-up": (39, range(13)), "pressure-to-pitch": (40, BIPOLAR), "keygroup-crossfade": (41, SWITCH),
    "lfo1-desync": (59, SWITCH), "voice-stealing": (61, SWITCH),
    "soft-level": (62, PERCENT), "soft-attack": (63, PERCENT), "soft-filter": (64, PERCENT),
    "program-tune-fine": (66, BIPOLAR), "output-level": (70, PERCENT), "legato": (72, SWITCH),
    "bend-down-raw": (73, range(13)), "bend-mode": (74, SWITCH), "transpose": (75, BIPOLAR),
    "lfo1-wave": (97, range(3)), "lfo2-wave": (98, range(3)), "lfo2-retrigger": (102, SWITCH),
    "portamento-time": (110, PERCENT), "portamento-type": (111, SWITCH), "portamento-enable": (112, SWITCH),
    "program-fx-bus": (113, range(5)),
}
PROGRAM.update({f"mod-{label}-source": (offset, range(14)) for offset, label in enumerate((
    "pan1", "pan2", "pan3", "amp1", "amp2", "lfo-rate", "lfo-depth", "lfo-delay",
    "filter1", "filter2", "filter3", "pitch", "amp3",
), 76)})
PROGRAM.update({f"mod-{label}-amount": (offset, BIPOLAR) for offset, label in enumerate((
    "pan1", "pan2", "pan3", "amp1", "amp2", "lfo-rate", "lfo-depth", "lfo-delay",
), 89)})

KEYGROUP = {
    "kg-note-low": (3, NOTE), "kg-note-high": (4, NOTE), "kg-tune-fine": (6, BIPOLAR),
    "cutoff": (7, PERCENT), "filter-key-track": (8, BIPOLAR),
    "filter-velocity": (9, BIPOLAR), "filter-pressure": (10, BIPOLAR), "filter-env": (11, BIPOLAR),
    "attack": (12, PERCENT), "decay": (13, PERCENT), "sustain": (14, PERCENT), "release": (15, PERCENT),
    "env1-velocity-attack": (16, BIPOLAR), "env1-velocity-release": (17, BIPOLAR),
    "env1-off-velocity-release": (18, BIPOLAR), "env1-key-decay-release": (19, BIPOLAR),
    "env2-rate1": (20, PERCENT), "env2-rate3": (21, PERCENT), "env2-level3": (22, PERCENT),
    "env2-rate4": (23, PERCENT), "env2-velocity-attack": (24, BIPOLAR),
    "env2-velocity-release": (25, BIPOLAR), "env2-off-velocity-release": (26, BIPOLAR),
    "env2-key-decay-release": (27, BIPOLAR), "env2-velocity-level": (28, BIPOLAR),
    "velocity-crossfade": (30, SWITCH),
    "resonance": (149, range(9)), "lfo1-to-pitch": (150, BIPOLAR),
    "mod-filter1-amount": (151, BIPOLAR), "mod-filter2-amount": (152, BIPOLAR),
    "mod-filter3-amount": (153, BIPOLAR), "mod-pitch-amount": (154, BIPOLAR), "mod-amp3-amount": (155, BIPOLAR),
    "env2-level1": (156, PERCENT), "env2-rate2": (157, PERCENT),
    "env2-level2": (158, PERCENT), "env2-level4": (159, PERCENT),
    "mute-group-raw": (160, (*range(32), 255)),
}
for zone in range(1, 5):
    base = 34 + (zone - 1) * 24
    KEYGROUP.update({f"zone{zone}-{label}": (base + offset, values) for label, offset, values in (
        ("velocity-low", 12, NOTE), ("velocity-high", 13, NOTE), ("tune-fine", 15, BIPOLAR),
        ("level", 16, BIPOLAR), ("filter", 17, BIPOLAR), ("pan", 18, BIPOLAR), ("playback", 19, range(5)),
    )})
    KEYGROUP[f"zone{zone}-fixed-pitch"] = (131 + zone, SWITCH)
    KEYGROUP[f"zone{zone}-velocity-start"] = (138 + 2 * zone, range(-32768, 32768))

FIELDS = {**{n: ("PSET", *spec) for n, spec in PROGRAM.items()},
          **{n: ("KSET", *spec) for n, spec in KEYGROUP.items()}}

# Calculated fields: compare the sampler's actual response across models, not
# whether it accepts an arbitrary value as a writable user setting.
OBSERVATION_FIELDS = {
    "key-crossfade-low": ("KSET", 32, range(100)),
    "key-crossfade-high": ("KSET", 33, range(100)),
}


def field_bytes(field, value):
    width = 2 if field.endswith("-velocity-start") else 1
    return (value & ((1 << (8 * width)) - 1)).to_bytes(width, "little")