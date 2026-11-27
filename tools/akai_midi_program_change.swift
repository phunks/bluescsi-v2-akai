import CoreMIDI
import Foundation

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}

let destinations = (0..<MIDIGetNumberOfDestinations()).compactMap { index -> (MIDIEndpointRef, MIDIUniqueID, String)? in
    let endpoint = MIDIGetDestination(index)
    var id: MIDIUniqueID = 0
    guard endpoint != 0, MIDIObjectGetIntegerProperty(endpoint, kMIDIPropertyUniqueID, &id) == noErr else { return nil }
    var name: Unmanaged<CFString>?
    _ = MIDIObjectGetStringProperty(endpoint, kMIDIPropertyDisplayName, &name)
    return (endpoint, id, name.map { $0.takeRetainedValue() as String } ?? "(unnamed)")
}
let args = Array(CommandLine.arguments.dropFirst())
if args == ["list"] {
    let rows: [[String: Any]] = destinations.map { ["id": $0.1, "name": $0.2] }
    do { FileHandle.standardOutput.write(try JSONSerialization.data(withJSONObject: rows) + Data([10])) }
    catch { fail("Unable to encode MIDI outputs: \(error)") }
} else {
    guard args.count == 4, args[0] == "send", let id = MIDIUniqueID(args[1]),
          let channel = UInt8(args[2]), channel < 16, let program = UInt8(args[3]), program < 128 else {
        fail("Expected list or send DESTINATION_ID CHANNEL_0_TO_15 PROGRAM_0_TO_127")
    }
    let matches = destinations.filter { $0.1 == id }
    guard matches.count == 1 else { fail("Expected exactly one MIDI output with ID \(id)") }
    var client: MIDIClientRef = 0
    var port: MIDIPortRef = 0
    var status = MIDIClientCreate("BlueSCSI AKAI" as CFString, nil, nil, &client)
    guard status == noErr else { fail("MIDIClientCreate: \(status)") }
    status = MIDIOutputPortCreate(client, "Program Change" as CFString, &port)
    guard status == noErr else { fail("MIDIOutputPortCreate: \(status)") }
    var packets = MIDIPacketList()
    let message: [UInt8] = [0xc0 | channel, program]
    message.withUnsafeBufferPointer { data in
        withUnsafeMutablePointer(to: &packets) { list in
            _ = MIDIPacketListAdd(list, MemoryLayout<MIDIPacketList>.size, MIDIPacketListInit(list), 0, data.count, data.baseAddress!)
        }
    }
    status = MIDISend(port, matches[0].0, &packets)
    guard status == noErr else { fail("MIDISend: \(status)") }
    Thread.sleep(forTimeInterval: 0.05)
    MIDIPortDispose(port)
    MIDIClientDispose(client)
}