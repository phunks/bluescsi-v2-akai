import unittest
from unittest.mock import patch

import bluescsi_akai_program_ops as ops
from test_bluescsi_akai_program import header, sysex


def listing(*names):
    return sysex(3, bytes((len(names), 0)) + b"".join(map(ops.encode_name, names)))


def program(name, index=0, groups=1, first=0, midi_number=0):
    raw = bytearray(192)
    raw[0], raw[42], raw[22] = 1, groups, 4
    raw[1] = first
    raw[15] = midi_number
    raw[3:15] = ops.encode_name(name)
    return header(7, bytes((index & 15, index >> 4)), raw)


class ProgramOpsTest(unittest.TestCase):
    def run_op(self, operation, args, replies, apply=True, error=None, **options):
        with patch.object(ops, "query"), patch.object(ops, "write_line"), \
                patch.object(ops, "read_line", return_value=ops.CAPS[operation][1]), \
                patch.object(ops, "exchange", side_effect=replies) as exchange:
            if error:
                with self.assertRaisesRegex(ValueError, error):
                    ops.operate(0, operation, *args, apply=apply, **options)
            else:
                self.assertEqual(ops.operate(0, operation, *args, apply=apply, **options)["applied"], apply)
            return [call.args[1] for call in exchange.call_args_list]

    def test_create_named_with_empty_keygroup(self):
        before, after = listing("BASE"), listing("NEW-KIT", "BASE")
        kg = bytearray(192)
        kg[0] = 2
        kg[1:3] = b"\xa0\x12"
        kg[34:46] = ops.encode_name("OLD SAMPLE")
        empty = bytearray(kg)
        for zone in range(4):
            base = 34 + zone * 24
            empty[base:base+12] = bytes((10,)) * 12
        ack = sysex(0x16, b"\0")
        status = sysex(1, bytes((0, 0, 4, 0, 2, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0)))
        commands = self.run_op("create", ("NEW-KIT", "BASE"), [before, program("BASE", groups=4, first=32),
            header(9, b"\0\0\0", kg), status, before, ack, after, program("NEW-KIT", groups=0),
            ack, after, program("NEW-KIT", midi_number=37), header(9, b"\0\0\0", empty)], midi_number=37)
        self.assertEqual([command.split()[0] for command in commands],
                         b"PLIST PDAT KDAT STAT PLIST PNEW PLIST PDAT KNEW PLIST PDAT KDAT".split())
        name = bytes.fromhex("18 0f 21 27 15 13 1e 0a 0a 0a 0a 0a")
        self.assertEqual(bytes.fromhex(commands[5][5:].decode())[6:30], ops.nibbles(name))
        self.assertEqual(bytes.fromhex(commands[5][5:].decode())[30:32], b"\x05\x02")
        self.assertEqual(bytes.fromhex(commands[5][5:].decode())[84:86], b"\x01\x00")
        for index in (5, 8):
            self.assertEqual(bytes.fromhex(commands[index][5:].decode())[2:6], bytes(4))
        self.assertEqual(bytes.fromhex(commands[8][5:].decode())[68:92], bytes((10, 0)) * 12)

    def test_create_refuses_used_program_number(self):
        kg = bytes((2,)) + bytes(191)
        status = sysex(1, bytes((0, 0, 4, 0, 2, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0)))
        commands = self.run_op("create", ("NEW-KIT", "BASE"), [listing("BASE"), program("BASE"),
                               header(9, b"\0\0\0", kg), status], midi_number=0, error="already in use")
        self.assertFalse(any(cmd.startswith(b"PNEW ") for cmd in commands))

    def test_create_rejects_template_without_keygroups_before_reading_kg0(self):
        commands = self.run_op("create", ("NEW-KIT", "BASE"), [listing("BASE"), program("BASE", groups=0)],
                               error="at least one Keygroup")
        self.assertEqual(commands, [b"PLIST", b"PDAT 00"])

    def test_create_rejects_lowercase_before_contacting_sampler(self):
        with patch.object(ops, "query") as query, self.assertRaises(ValueError):
            ops.operate(0, "create", "new-kit", "BASE", apply=True)
        query.assert_not_called()

    def test_rename_re_resolves_index_and_checks_header(self):
        before = listing("OLD", "BASE")
        commands = self.run_op("rename", ("OLD", "NEW"), [before, program("OLD"), before,
            sysex(0x16, b"\0"), listing("BASE", "NEW"), program("NEW", 1)])
        self.assertEqual(commands[3], b"PREN " + (b"\0" + ops.encode_name("OLD") + ops.encode_name("NEW")).hex().encode())
        self.assertEqual(commands[-1], b"PDAT 01")

    def test_delete_dry_run_and_apply(self):
        before = listing("BASE", "TRASH")
        replies = [before, program("TRASH", 1)]
        self.assertEqual(self.run_op("delete", ("TRASH",), replies, apply=False), [b"PLIST", b"PDAT 01"])
        commands = self.run_op("delete", ("TRASH",), replies + [before, sysex(0x16, b"\0"), listing("BASE")])
        self.assertEqual(commands[3], b"PDEL " + (b"\1" + ops.encode_name("TRASH")).hex().encode())
        self.assertEqual(commands[-1], b"PLIST")

    def test_no_write_on_collision_last_program_or_changed_list(self):
        before = listing("OLD", "BASE")
        self.assertEqual(self.run_op("rename", ("OLD", "BASE"), [before, program("OLD")],
                                     error="already exists"), [b"PLIST", b"PDAT 00"])
        self.assertEqual(self.run_op("delete", ("OLD",), [listing("OLD"), program("OLD")],
                                     error="last Program"), [b"PLIST", b"PDAT 00"])
        self.assertEqual(self.run_op("delete", ("OLD",), [before, program("OLD"), listing("BASE", "OLD")],
                                     error="nothing written"), [b"PLIST", b"PDAT 00", b"PLIST"])

    def test_ack_without_effect_is_not_success(self):
        before = listing("OLD", "BASE")
        commands = self.run_op("delete", ("OLD",), [before, program("OLD"), before, sysex(0x16, b"\0"), before],
                               error="no retry or rollback")
        self.assertEqual(sum(command.startswith(b"PDEL ") for command in commands), 1)

    def test_append_uses_expected_count_and_verifies_old_and_new_tail(self):
        before = listing("KIT")
        group = b"\x02\xff\xff" + b"\x0a" * 189
        status = sysex(1, bytes((0, 0, 4, 0, 1, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0)))
        preflight = [before, program("KIT"), status, header(9, b"\0\0\0", group)]
        self.assertEqual(self.run_op("add-keygroup", ("KIT",), preflight, apply=False),
                         [b"PLIST", b"PDAT 00", b"STAT", b"KDAT 0000"])
        replies = preflight + [before, sysex(0x16, b"\0"), before, program("KIT", groups=2),
            header(9, b"\0\0\0", b"\x02\x35\0" + group[3:]), header(9, b"\0\0\x01", group)]
        commands = self.run_op("add-keygroup", ("KIT",), replies)
        self.assertEqual(commands[5], b"KADD " + (b"\0\x01" + ops.encode_name("KIT")).hex().encode())
        replies[-1] = header(9, b"\0\0\x01", group[:34] + b"\x0b" + group[35:])
        self.run_op("add-keygroup", ("KIT",), replies, error="not an empty tail")

    def test_lifecycle_edits_and_restores_only_group_one(self):
        group0 = b"\x02\x35\0" + bytes(189)
        group1 = b"\x02\xff\xff\x00\x7f" + bytes(187)
        edited = group1[:3] + b"\x3c\x3c" + group1[5:]
        with patch.object(ops, "query"), patch.object(ops, "require_cap"), \
                patch.object(ops, "exchange"), patch.object(ops, "parse_status", return_value={"free_header_blocks": 3}), \
                patch.object(ops, "program_list", side_effect=[['BASE'], ['BASE', 'KIT'], ['BASE', 'KIT'],
                    ['BASE', 'KIT'], ['BASE', 'NEW'], ['BASE']]), \
                patch.object(ops, "program_header", return_value=bytes(42) + b"\x02"), \
                patch.object(ops, "keygroup_header", side_effect=[group0, group1, edited, group0,
                    group1, group0, group0, group1]), \
                patch.object(ops, "operate") as operate, patch.object(ops, "send_write") as write:
            ops.lifecycle(0, "KIT", "BASE", "NEW", apply=True)
        self.assertEqual([call.args[1] for call in operate.call_args_list],
                         ["create", "create", "add-keygroup", "rename", "delete"])
        self.assertEqual([call.args[1:] for call in write.call_args_list],
                         [(b"KSET", b"\x01\0\x01" + ops.nibbles(raw)) for raw in (edited, group1)])

    def test_delete_keygroup_checks_survivors_and_samples(self):
        before = listing("KIT", "BASE")
        raw = [b"\x02" + link + ops.encode_name(name) + bytes(177) for link, name in
               ((b"\x33\0", "ONE"), (b"\x34\0", "TWO"), (b"\xff\xff", "THREE"))]

        def kg(index, data):
            return header(9, bytes((0, 0, index)), data)

        preflight = [before, program("KIT", groups=3, first=50), *(kg(i, data) for i, data in enumerate(raw))]
        with patch.object(ops, "list_samples", return_value=["ONE", "TWO", "THREE"]):
            preview = self.run_op("delete-keygroup", ("KIT", 1), preflight, apply=False)
            self.assertEqual(preview[-1], b"KDAT 0002")
            self.assertFalse(any(cmd.startswith(b"KDEL ") for cmd in preview))
            replies = preflight + [before, sysex(0x16, b"\0"), before, program("KIT", groups=2, first=50),
                                  kg(0, raw[0][:1] + b"\x34\0" + raw[0][3:]), kg(1, raw[2])]
            commands = self.run_op("delete-keygroup", ("KIT", 1), replies)
            self.assertEqual(commands[6], b"KDEL " + (b"\0\x03\x01\x33\0" + ops.encode_name("KIT")).hex().encode())
            replies[-1] = kg(1, raw[1])
            commands = self.run_op("delete-keygroup", ("KIT", 1), replies, error="Surviving Keygroup 1 changed")
            self.assertEqual(sum(cmd.startswith(b"KDEL ") for cmd in commands), 1)
        with patch.object(ops, "list_samples", side_effect=[["ONE", "TWO", "THREE"], ["ONE", "THREE"]]):
            self.run_op("delete-keygroup", ("KIT", 1), replies, error="Sample list changed")

    def test_delete_keygroup_refuses_last_and_invalid_index(self):
        before = listing("KIT")
        for count, selector, error in ((1, 0, "last Keygroup"), (2, -1, "index must"), (2, 2, "index must")):
            with self.subTest(count=count, selector=selector):
                commands = self.run_op("delete-keygroup", ("KIT", selector),
                                       [before, program("KIT", groups=count)], error=error)
                self.assertEqual(commands, [b"PLIST", b"PDAT 00"])