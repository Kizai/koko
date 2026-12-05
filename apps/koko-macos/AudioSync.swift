@preconcurrency import AVFoundation
import AudioToolbox
import CoreAudio
import CoreMedia
import Foundation
import Network
import os
@preconcurrency import ScreenCaptureKit

enum HostAudioVolume {
    static func read() -> (level: Int, muted: Bool) {
        guard let device = defaultOutputDevice() else { return (50, false) }
        var volume = Float32(0.5)
        var size = UInt32(MemoryLayout<Float32>.size)
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
            mScope: kAudioObjectPropertyScopeOutput,
            mElement: kAudioObjectPropertyElementMain
        )
        if AudioObjectHasProperty(device, &address) {
            _ = AudioObjectGetPropertyData(device, &address, 0, nil, &size, &volume)
        } else {
            var scalar = AudioObjectPropertyAddress(
                mSelector: kAudioDevicePropertyVolumeScalar,
                mScope: kAudioObjectPropertyScopeOutput,
                mElement: 1
            )
            if AudioObjectHasProperty(device, &scalar) {
                _ = AudioObjectGetPropertyData(device, &scalar, 0, nil, &size, &volume)
            }
        }
        var muted = UInt32(0)
        var muteSize = UInt32(MemoryLayout<UInt32>.size)
        var muteAddress = AudioObjectPropertyAddress(
            mSelector: kAudioDevicePropertyMute,
            mScope: kAudioObjectPropertyScopeOutput,
            mElement: kAudioObjectPropertyElementMain
        )
        if AudioObjectHasProperty(device, &muteAddress) {
            _ = AudioObjectGetPropertyData(device, &muteAddress, 0, nil, &muteSize, &muted)
        }
        return (max(0, min(100, Int((volume * 100).rounded()))), muted != 0)
    }

    static func write(level: Int) -> (level: Int, muted: Bool) {
        let clamped = max(0, min(100, level))
        guard let device = defaultOutputDevice() else { return (clamped, false) }
        var volume = Float32(clamped) / 100.0
        let size = UInt32(MemoryLayout<Float32>.size)
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
            mScope: kAudioObjectPropertyScopeOutput,
            mElement: kAudioObjectPropertyElementMain
        )
        if AudioObjectHasProperty(device, &address) {
            _ = AudioObjectSetPropertyData(device, &address, 0, nil, size, &volume)
        } else {
            for channel: UInt32 in [1, 2] {
                var scalar = AudioObjectPropertyAddress(
                    mSelector: kAudioDevicePropertyVolumeScalar,
                    mScope: kAudioObjectPropertyScopeOutput,
                    mElement: channel
                )
                if AudioObjectHasProperty(device, &scalar) {
                    _ = AudioObjectSetPropertyData(device, &scalar, 0, nil, size, &volume)
                }
            }
        }
        return read()
    }

    private static func defaultOutputDevice() -> AudioObjectID? {
        var device = AudioObjectID(kAudioObjectUnknown)
        var size = UInt32(MemoryLayout<AudioObjectID>.size)
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDefaultOutputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        let status = AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size, &device)
        guard status == noErr, device != kAudioObjectUnknown else { return nil }
        return device
    }
}

/// Low-delay AAC encoder using exact frame slicing so chunk boundaries never drift or tear.
final class LowDelayAACEncoder {
    private let converter: AVAudioConverter
    private let pcmFormat: AVAudioFormat
    private let aacFormat: AVAudioFormat
    let framesPerPacket: Int
    let formatID: AudioFormatID
    private var leftFIFO: [Float] = []
    private var rightFIFO: [Float] = []
    private var sequence: UInt32 = 0
    private var pendingConverterFrames = 0
    private(set) var formatHeader: Data?

    init(targetBitrate: Int = 192_000) throws {
        guard let pcm = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2) else {
            throw VideoError.codec
        }
        self.pcmFormat = pcm

        var eldDesc = AudioStreamBasicDescription(
            mSampleRate: 48_000,
            mFormatID: kAudioFormatMPEG4AAC_ELD,
            mFormatFlags: 0,
            mBytesPerPacket: 0,
            mFramesPerPacket: 480,
            mBytesPerFrame: 0,
            mChannelsPerFrame: 2,
            mBitsPerChannel: 0,
            mReserved: 0
        )
        if let eld = AVAudioFormat(streamDescription: &eldDesc),
           let conv = AVAudioConverter(from: pcm, to: eld) {
            self.aacFormat = eld
            self.converter = conv
            self.framesPerPacket = 480
            self.formatID = kAudioFormatMPEG4AAC_ELD
        } else {
            let lcSettings: [String: Any] = [
                AVFormatIDKey: kAudioFormatMPEG4AAC,
                AVSampleRateKey: 48_000,
                AVNumberOfChannelsKey: 2,
                AVEncoderBitRateKey: min(targetBitrate, 128_000),
            ]
            guard let lc = AVAudioFormat(settings: lcSettings),
                  let conv = AVAudioConverter(from: pcm, to: lc) else {
                throw VideoError.codec
            }
            self.aacFormat = lc
            self.converter = conv
            self.framesPerPacket = 1024
            self.formatID = kAudioFormatMPEG4AAC
        }
        setBitrate(targetBitrate)
        leftFIFO.reserveCapacity(4096)
        rightFIFO.reserveCapacity(4096)
    }

    func setBitrate(_ requested: Int) {
        let ceiling = formatID == kAudioFormatMPEG4AAC_ELD ? requested : min(requested, 128_000)
        let rates = converter.applicableEncodeBitRates?.map(\.intValue).filter { $0 > 0 } ?? []
        converter.bitRate = rates.filter { $0 <= ceiling }.max() ?? rates.min() ?? ceiling
    }

    func encode(_ sample: CMSampleBuffer) -> [Data] {
        guard let channels = Self.extractStereoFloat32(from: sample) else { return [] }
        return encodePlanar(left: channels.left, right: channels.right)
    }

    func encodePlanar(left: [Float], right: [Float]) -> [Data] {
        let count = min(left.count, right.count)
        guard count > 0 else { return [] }
        leftFIFO.append(contentsOf: left.prefix(count))
        rightFIFO.append(contentsOf: right.prefix(count))

        var output: [Data] = []
        while leftFIFO.count >= framesPerPacket {
            guard let chunk = AVAudioPCMBuffer(pcmFormat: pcmFormat, frameCapacity: AVAudioFrameCount(framesPerPacket)),
                  let channelData = chunk.floatChannelData else { break }
            chunk.frameLength = AVAudioFrameCount(framesPerPacket)
            leftFIFO.withUnsafeBufferPointer { ptr in
                _ = memcpy(channelData[0], ptr.baseAddress!, framesPerPacket * MemoryLayout<Float>.size)
            }
            rightFIFO.withUnsafeBufferPointer { ptr in
                _ = memcpy(channelData[1], ptr.baseAddress!, framesPerPacket * MemoryLayout<Float>.size)
            }
            leftFIFO.removeFirst(framesPerPacket)
            rightFIFO.removeFirst(framesPerPacket)

            let compressed = AVAudioCompressedBuffer(format: aacFormat, packetCapacity: 2, maximumPacketSize: 1024)
            var provided = false
            var error: NSError?
            let status = converter.convert(to: compressed, error: &error) { _, outStatus in
                if !provided {
                    provided = true
                    outStatus.pointee = .haveData
                    return chunk
                }
                outStatus.pointee = .noDataNow
                return nil
            }
            if provided { pendingConverterFrames += framesPerPacket }
            guard error == nil, status != .error, compressed.packetCount > 0 else { continue }
            if formatHeader == nil, let cookie = converter.magicCookie ?? aacFormat.magicCookie, !cookie.isEmpty {
                formatHeader = Self.packHeader(
                    formatID: formatID, sampleRate: 48_000, channels: 2,
                    framesPerPacket: UInt32(framesPerPacket), cookie: cookie
                )
            }
            let base = compressed.data.assumingMemoryBound(to: UInt8.self)
            if let descs = compressed.packetDescriptions {
                for index in 0..<Int(compressed.packetCount) {
                    let desc = descs[index]
                    let raw = Data(bytes: base.advanced(by: Int(desc.mStartOffset)), count: Int(desc.mDataByteSize))
                    output.append(Self.packFrame(sequence: sequence, payload: raw))
                    pendingConverterFrames -= framesPerPacket
                    sequence &+= 1
                }
            } else if compressed.byteLength > 0 {
                let raw = Data(bytes: base, count: Int(compressed.byteLength))
                output.append(Self.packFrame(sequence: sequence, payload: raw))
                pendingConverterFrames -= framesPerPacket
                sequence &+= 1
            }
        }
        return output
    }

    func nextPacketTime(at sampleTime: CMTime) -> CMTime {
        let pending = leftFIFO.count + pendingConverterFrames + Int(converter.primeInfo.leadingFrames)
        return CMTimeSubtract(sampleTime, CMTime(value: Int64(pending), timescale: 48_000))
    }

    static func packHeader(
        formatID: UInt32, sampleRate: UInt32, channels: UInt16, framesPerPacket: UInt32, cookie: Data
    ) -> Data {
        var header = Data(capacity: 14 + cookie.count)
        for value in [formatID.bigEndian, sampleRate.bigEndian] {
            var v = value
            Swift.withUnsafeBytes(of: &v) { header.append(contentsOf: $0) }
        }
        var ch = channels.bigEndian
        Swift.withUnsafeBytes(of: &ch) { header.append(contentsOf: $0) }
        var fpp = framesPerPacket.bigEndian
        Swift.withUnsafeBytes(of: &fpp) { header.append(contentsOf: $0) }
        header.append(cookie)
        return header
    }

    static func packFrame(sequence: UInt32, payload: Data) -> Data {
        var data = Data(capacity: 4 + payload.count)
        var seq = sequence.bigEndian
        Swift.withUnsafeBytes(of: &seq) { data.append(contentsOf: $0) }
        data.append(payload)
        return data
    }

    private static func extractStereoFloat32(from sample: CMSampleBuffer) -> (left: [Float], right: [Float])? {
        guard let desc = CMSampleBufferGetFormatDescription(sample),
              let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(desc)?.pointee else { return nil }
        let frames = CMSampleBufferGetNumSamples(sample)
        guard frames > 0 else { return nil }

        var block: CMBlockBuffer?
        var listSize = 0
        CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sample, bufferListSizeNeededOut: &listSize, bufferListOut: nil, bufferListSize: 0,
            blockBufferAllocator: nil, blockBufferMemoryAllocator: nil, flags: 0, blockBufferOut: &block
        )
        let raw = UnsafeMutableRawPointer.allocate(byteCount: listSize, alignment: MemoryLayout<AudioBufferList>.alignment)
        defer { raw.deallocate() }
        let listPtr = raw.bindMemory(to: AudioBufferList.self, capacity: 1)
        guard CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sample, bufferListSizeNeededOut: nil, bufferListOut: listPtr, bufferListSize: listSize,
            blockBufferAllocator: nil, blockBufferMemoryAllocator: nil,
            flags: kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, blockBufferOut: &block
        ) == noErr else { return nil }

        let buffers = UnsafeMutableAudioBufferListPointer(listPtr)
        let isNonInterleaved = (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0
        if isNonInterleaved, buffers.count >= 1, let ch0 = buffers[0].mData {
            let p0 = ch0.assumingMemoryBound(to: Float.self)
            let left = Array(UnsafeBufferPointer(start: p0, count: frames))
            if buffers.count >= 2, let ch1 = buffers[1].mData {
                let p1 = ch1.assumingMemoryBound(to: Float.self)
                let right = Array(UnsafeBufferPointer(start: p1, count: frames))
                return (left, right)
            }
            return (left, left)
        } else if let data = buffers.first?.mData {
            let channels = max(1, Int(asbd.mChannelsPerFrame))
            let ptr = data.assumingMemoryBound(to: Float.self)
            var left = [Float](repeating: 0, count: frames)
            var right = [Float](repeating: 0, count: frames)
            for i in 0..<frames {
                left[i] = ptr[i * channels]
                right[i] = ptr[i * channels + (channels > 1 ? 1 : 0)]
            }
            return (left, right)
        }
        return nil
    }
}

/// Decodes `LowDelayAACEncoder` packets back into standard non-interleaved Float32 PCM buffers.
final class LowDelayAACDecoder {
    private var converter: AVAudioConverter?
    private var aacFormat: AVAudioFormat?
    let pcmFormat: AVAudioFormat
    private(set) var framesPerPacket: AVAudioFrameCount = 480

    init?() {
        guard let pcm = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2) else { return nil }
        self.pcmFormat = pcm
    }

    func configure(header: Data) -> Bool {
        guard header.count > 14 else { return false }
        let formatID = header.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 0, as: UInt32.self).bigEndian }
        let sampleRate = header.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 4, as: UInt32.self).bigEndian }
        let channels = header.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 8, as: UInt16.self).bigEndian }
        let fpp = header.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 10, as: UInt32.self).bigEndian }
        let cookie = header.subdata(in: 14..<header.count)

        var asbd = AudioStreamBasicDescription(
            mSampleRate: Float64(sampleRate),
            mFormatID: formatID,
            mFormatFlags: 0,
            mBytesPerPacket: 0,
            mFramesPerPacket: fpp,
            mBytesPerFrame: 0,
            mChannelsPerFrame: UInt32(channels),
            mBitsPerChannel: 0,
            mReserved: 0
        )
        var desc: CMAudioFormatDescription?
        let status = cookie.withUnsafeBytes { raw in
            CMAudioFormatDescriptionCreate(
                allocator: nil, asbd: &asbd, layoutSize: 0, layout: nil,
                magicCookieSize: cookie.count, magicCookie: raw.baseAddress,
                extensions: nil, formatDescriptionOut: &desc
            )
        }
        guard status == noErr, let desc else { return false }
        let source = AVAudioFormat(cmAudioFormatDescription: desc)
        guard let conv = AVAudioConverter(from: source, to: pcmFormat) else { return false }
        self.aacFormat = source
        self.converter = conv
        self.framesPerPacket = AVAudioFrameCount(max(256, fpp))
        return true
    }

    func decode(frame: Data) -> AVAudioPCMBuffer? {
        guard frame.count > 4, let converter, let aacFormat else { return nil }
        let payload = frame.subdata(in: 4..<frame.count)
        let compressed = AVAudioCompressedBuffer(
            format: aacFormat, packetCapacity: 1, maximumPacketSize: max(1024, payload.count)
        )
        payload.withUnsafeBytes { raw in
            _ = memcpy(compressed.data, raw.baseAddress!, payload.count)
        }
        compressed.byteLength = UInt32(payload.count)
        compressed.packetCount = 1
        compressed.packetDescriptions?.pointee = AudioStreamPacketDescription(
            mStartOffset: 0, mVariableFramesInPacket: 0, mDataByteSize: UInt32(payload.count)
        )

        guard let outPCM = AVAudioPCMBuffer(pcmFormat: pcmFormat, frameCapacity: framesPerPacket * 2) else {
            return nil
        }
        var supplied = false
        var error: NSError?
        let status = converter.convert(to: outPCM, error: &error) { _, outStatus in
            if !supplied {
                supplied = true
                outStatus.pointee = .haveData
                return compressed
            }
            outStatus.pointee = .noDataNow
            return nil
        }
        guard error == nil, status != .error, outPCM.frameLength > 0 else { return nil }
        return outPCM
    }
}

/// Playout depth for 10 ms network sound packets. It starts shallow for low delay, deepens a
/// little each time the network leaves it empty, and slowly shallows again once arrivals are
/// steady. Packets beyond the depth plus a margin are dropped so a burst after a stall never
/// turns into lasting delay.
struct AudioJitterBuffer {
    static let minTarget = 3
    static let maxTarget = 16
    /// Steady playback this long lets the buffer give back one packet of delay.
    static let calmPeriod = 6.0
    private(set) var target = minTarget
    private(set) var queued = 0
    private(set) var playing = false
    private(set) var underruns = 0
    private var calmSince = 0.0

    var limit: Int { target + max(3, target / 2) }

    /// A packet is ready. Returns whether to schedule it, and whether playback should start.
    mutating func arrive(now: Double) -> (schedule: Bool, start: Bool) {
        if queued >= limit { return (false, false) }
        queued += 1
        if !playing {
            guard queued >= target else { return (true, false) }
            playing = true
            calmSince = now
            return (true, true)
        }
        if now - calmSince >= Self.calmPeriod {
            target = max(Self.minTarget, target - 1)
            calmSince = now
        }
        return (true, false)
    }

    /// A scheduled packet finished playing. Returns true when the queue ran dry, so playback
    /// pauses and refills to a deeper target instead of stuttering packet by packet.
    mutating func played(now: Double) -> Bool {
        queued = max(0, queued - 1)
        guard playing, queued == 0 else { return false }
        playing = false
        underruns += 1
        target = min(Self.maxTarget, target + 2)
        calmSince = now
        return true
    }

    /// Discards what was queued but keeps the learned depth.
    mutating func restart() {
        queued = 0
        playing = false
    }
}

/// Plays remote audio on its own serial queue, away from the main thread. The decoder sees
/// every packet in order so its state stays continuous; the jitter buffer decides which decoded
/// packets are played. Up to three missing packets are covered by a fading copy of the last
/// sound, and any discontinuity fades back in instead of clicking.
final class LiveAudioPlayer: @unchecked Sendable {
    private let queue = DispatchQueue(label: "KoKo.audio.play", qos: .userInteractive)
    private let engine = AVAudioEngine()
    private let node = AVAudioPlayerNode()
    private let pcmFormat = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2)
    // Only touched on `queue`.
    private var decoder: LowDelayAACDecoder?
    private var formatHeader: Data?
    private var buffer = AudioJitterBuffer()
    private var generation = 0
    private var muted = false
    private var lastSequence: UInt32?
    private var lastSound: AVAudioPCMBuffer?
    private var fadeIn = true

    init() {
        guard let pcmFormat else { return }
        engine.attach(node)
        engine.connect(node, to: engine.mainMixerNode, format: pcmFormat)
    }

    func setMuted(_ value: Bool) {
        queue.async { [self] in
            muted = value
            applyVolume()
        }
    }

    func setFormat(_ header: Data) {
        queue.async { [self] in
            formatHeader = header
            reset()
        }
    }

    /// `frame` is a big-endian sequence number followed by one AAC access unit.
    func enqueue(_ frame: Data) {
        queue.async { [self] in
            guard let decoder, frame.count > 4 else { return }
            let sequence = frame.withUnsafeBytes { UInt32(bigEndian: $0.loadUnaligned(as: UInt32.self)) }
            var missing: UInt32 = 0
            if let lastSequence {
                let distance = sequence &- lastSequence
                // A repeat or a packet older than one already played.
                if distance == 0 || distance >= 1 << 31 { return }
                missing = distance - 1
            }
            lastSequence = sequence
            guard let pcm = decoder.decode(frame: frame) else {
                fadeIn = true
                return
            }
            if !engine.isRunning {
                do {
                    try engine.start()
                    applyVolume()
                } catch {
                    return
                }
            }
            let now = ProcessInfo.processInfo.systemUptime
            if missing > 0 {
                if missing <= 3, buffer.playing, let lastSound {
                    for step in 0..<Int(missing) {
                        if let cover = Self.conceal(lastSound, step: step, of: Int(missing)) {
                            _ = schedule(cover, now: now)
                        }
                    }
                }
                fadeIn = true
            }
            if fadeIn {
                Self.fadeIn(pcm)
                fadeIn = false
            }
            if !schedule(pcm, now: now) { fadeIn = true }
            lastSound = pcm
        }
    }

    func stop() {
        queue.async { [self] in
            reset()
            buffer = AudioJitterBuffer()
            decoder = nil
            formatHeader = nil
        }
    }

    private func schedule(_ pcm: AVAudioPCMBuffer, now: Double) -> Bool {
        let step = buffer.arrive(now: now)
        guard step.schedule else { return false }
        let generation = self.generation
        node.scheduleBuffer(pcm, completionCallbackType: .dataPlayedBack) { [weak self] _ in
            guard let self else { return }
            queue.async { [self] in
                guard generation == self.generation else { return }
                if buffer.played(now: ProcessInfo.processInfo.systemUptime) {
                    node.pause()
                    fadeIn = true
                }
            }
        }
        if step.start { node.play() }
        return true
    }

    /// Discards scheduled audio and starts the decoder over. Older buffers' completion handlers
    /// see a stale generation and do not touch the new queue count.
    private func reset() {
        generation += 1
        node.stop()
        buffer.restart()
        lastSequence = nil
        lastSound = nil
        fadeIn = true
        if let formatHeader {
            decoder = LowDelayAACDecoder()
            if decoder?.configure(header: formatHeader) != true {
                decoder = nil
            }
        } else {
            decoder = nil
        }
    }

    private func applyVolume() {
        if engine.isRunning {
            engine.mainMixerNode.outputVolume = muted ? 0 : 1
        }
    }

    /// Part `step` of a gap `count` packets long: the last sound again, fading so the whole gap
    /// goes from full level to silence.
    static func conceal(_ sound: AVAudioPCMBuffer, step: Int, of count: Int) -> AVAudioPCMBuffer? {
        guard let source = sound.floatChannelData,
              let copy = AVAudioPCMBuffer(pcmFormat: sound.format, frameCapacity: sound.frameLength),
              let target = copy.floatChannelData else { return nil }
        let frames = Int(sound.frameLength)
        copy.frameLength = sound.frameLength
        let start = 1 - Float(step) / Float(count)
        let end = 1 - Float(step + 1) / Float(count)
        for channel in 0..<Int(sound.format.channelCount) {
            for i in 0..<frames {
                let gain = start + (end - start) * Float(i) / Float(max(1, frames - 1))
                target[channel][i] = source[channel][i] * gain
            }
        }
        return copy
    }

    /// Ramps the first 2 ms up from silence.
    static func fadeIn(_ sound: AVAudioPCMBuffer) {
        guard let data = sound.floatChannelData else { return }
        let frames = min(Int(sound.frameLength), 96)
        for channel in 0..<Int(sound.format.channelCount) {
            for i in 0..<frames { data[channel][i] *= Float(i) / Float(frames) }
        }
    }
}

private final class AudioOnlyOutput: NSObject, SCStreamOutput, SCStreamDelegate, Sendable {
    private struct Sample: @unchecked Sendable { let buffer: CMSampleBuffer }
    private let continuation: AsyncStream<CMSampleBuffer>.Continuation

    init(_ continuation: AsyncStream<CMSampleBuffer>.Continuation) {
        self.continuation = continuation
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .audio, CMSampleBufferDataIsReady(sample) else { return }
        let wrapped = Sample(buffer: sample)
        continuation.yield(wrapped.buffer)
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        continuation.finish()
    }
}

/// Cumulative ACKs measure how late compressed sound reaches the controller. On a weak link
/// the ACKs themselves ride a stream that can stall behind one lost packet, so a late ACK only
/// lowers the bitrate; sound keeps flowing and the QUIC datagram queue drops what goes stale.
/// Only a link that has returned nothing for a long while is reduced to occasional probes.
struct AudioFlow {
    private var pending: [(sequence: UInt32, time: Double)] = []
    private var bestRTT: Double?
    private var windowMinimum = Double.infinity
    private var measuredSince: Double?
    private var lastPressure = -Double.infinity
    private var lastChange = -Double.infinity
    private var lastAck: Double?
    private var lastProbe = -Double.infinity
    private var started: Double?
    /// AAC-ELD stereo at 48 kHz cannot go below 64 kbps.
    private static let rates = [64_000, 80_000, 96_000, 128_000, 192_000]
    /// With no ACK for this long the link is treated as gone rather than slow.
    static let silentLink = 1.5
    private var level = 2
    var bitrate: Int { Self.rates[level] }

    mutating func acknowledge(_ sequence: UInt32, now: Double) {
        lastAck = now
        // Everything up to the acknowledged packet has been answered for.
        guard let index = pending.lastIndex(where: { sequence &- $0.sequence < 1 << 31 }) else { return }
        let matched = pending[index].sequence == sequence
        let delay = max(0, now - pending[index].time)
        pending.removeFirst(index + 1)
        guard matched else { return }
        if measuredSince == nil { measuredSince = now }
        windowMinimum = min(windowMinimum, delay)
        if now - (measuredSince ?? now) >= 8 {
            bestRTT = windowMinimum
            windowMinimum = .infinity
            measuredSince = now
        }
        bestRTT = min(bestRTT ?? delay, delay)
        if delay > (bestRTT ?? delay) + 0.045 { congested(now) }
    }

    private mutating func congested(_ now: Double) {
        lastPressure = now
        if now - lastChange >= 0.5 {
            level = max(0, level - 1)
            lastChange = now
        }
    }

    mutating func admit(_ sequence: UInt32, duration: Double, now: Double) -> Bool {
        if started == nil { started = now }
        // Sound unanswered this long is too late to play: count it as lost and as pressure.
        let window = min(0.8, max(0.3, (bestRTT ?? 0.15) + 0.25))
        if let oldest = pending.first, now - oldest.time >= window {
            congested(now)
            pending.removeAll { now - $0.time >= window }
        }
        if now - (lastAck ?? started ?? now) >= Self.silentLink {
            congested(now)
            // Probe with fresh audio so a returning link can acknowledge us again.
            guard now - lastProbe >= 0.12 else { return false }
            lastProbe = now
        }
        if let bestRTT, now - max(lastPressure, lastChange, started ?? now) >= 6 {
            let maxLevel = bestRTT < 0.025 ? Self.rates.count - 1 : Self.rates.count - 2
            level = min(maxLevel, level + 1)
            lastChange = now
        }
        pending.append((sequence, now))
        return true
    }
}

/// Captures system audio and writes `AAC-ELD` records to its own dedicated Unix socket -> QUIC stream.
func streamDesktopAudio(socket: String, timestamps: Bool, feedback: Bool) async {
    let connection = NWConnection(to: .unix(path: socket), using: .tcp)
    let queue = DispatchQueue(label: "KoKo.audio.capture")
    // A controller with feedback bounds the backlog itself, so a short buffer keeps latency low.
    // Without feedback (Mac controllers) a dropped capture buffer is an audible click, and the
    // controller already discards audio queued past 80 ms, so keep room for a busy moment.
    let (samples, continuation) = AsyncStream<CMSampleBuffer>.makeStream(
        bufferingPolicy: .bufferingNewest(feedback ? 4 : 32)
    )
    connection.start(queue: queue)
    let flow = OSAllocatedUnfairLock(initialState: AudioFlow())
    if feedback {
        readMediaFeedback(from: connection, received: { records, now in
            flow.withLock { state in
                for (kind, sequence) in records where kind == .ack { state.acknowledge(sequence, now: now) }
            }
        }, ended: { continuation.finish() })
    } else {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 1) { _, _, _, _ in continuation.finish() }
    }
    defer { connection.cancel() }

    do {
        guard CGPreflightScreenCaptureAccess() else { throw ScreenCaptureError.permissionRequired }
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        guard let display = content.displays.first(where: { $0.displayID == CGMainDisplayID() }) ?? content.displays.first else {
            throw ScreenCaptureError.displayUnavailable
        }
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let config = SCStreamConfiguration()
        config.width = 2
        config.height = 2
        config.minimumFrameInterval = CMTime(value: 1, timescale: 1)
        config.showsCursor = false
        config.capturesAudio = true
        config.sampleRate = 48_000
        config.channelCount = 2

        let delegate = AudioOnlyOutput(continuation)
        let stream = SCStream(filter: filter, configuration: config, delegate: delegate)
        try stream.addStreamOutput(delegate, type: .audio, sampleHandlerQueue: queue)
        try await stream.startCapture()
        do {
            var target = feedback ? flow.withLock { $0.bitrate } : 192_000
            let encoder = try LowDelayAACEncoder(targetBitrate: target)
            if feedback {
                sendMediaRecord(.streamInfo, bytes: try JSONEncoder().encode(VideoStreamInfo(audioFeedback: true)), over: connection)
            }
            var sentHeader = false
            var nextClock = CMTime.negativeInfinity
            for await sample in samples {
                if feedback {
                    let rate = flow.withLock { $0.bitrate }
                    if rate != target { encoder.setBitrate(rate); target = rate }
                }
                var pts = encoder.nextPacketTime(at: sample.presentationTimeStamp)
                let packets = encoder.encode(sample)
                if !sentHeader, let header = encoder.formatHeader {
                    sendMediaRecord(.audioFormat, bytes: header, over: connection)
                    sentHeader = true
                }
                guard sentHeader else { continue }
                for packet in packets {
                    let step = CMTime(value: Int64(encoder.framesPerPacket), timescale: 48_000)
                    defer { pts = CMTimeAdd(pts, step) }
                    if feedback {
                        let sequence = packet.withUnsafeBytes { UInt32(bigEndian: $0.loadUnaligned(as: UInt32.self)) }
                        if !flow.withLock({ $0.admit(sequence, duration: step.seconds, now: ProcessInfo.processInfo.systemUptime) }) {
                            nextClock = .negativeInfinity
                            continue
                        }
                    }
                    if timestamps, pts.isNumeric, pts >= nextClock {
                        let us = CMTimeConvertScale(pts, timescale: 1_000_000, method: .default).value
                        sendMediaRecord(.streamInfo, bytes: try JSONEncoder().encode(VideoStreamInfo(audioPTSUs: us)), over: connection)
                        nextClock = CMTimeAdd(pts, CMTime(value: 1, timescale: 2))
                    }
                    sendMediaRecord(.audioFrame, bytes: packet, over: connection)
                }
            }
        } catch {
            try? await stream.stopCapture()
            throw error
        }
        try? await stream.stopCapture()
    } catch {
        let code = (error as? ScreenCaptureError)?.rawValue ?? "capture_failed"
        sendMediaRecord(.error, bytes: Data(code.utf8), over: connection)
    }
}

private func sendMediaRecord(_ kind: VideoRecord, bytes: Data, over connection: NWConnection) {
    var packet = Data(capacity: 5 + bytes.count)
    var bigEndian = UInt32(bytes.count + 1).bigEndian
    Swift.withUnsafeBytes(of: &bigEndian) { packet.append(contentsOf: $0) }
    packet.append(kind.rawValue)
    packet.append(bytes)
    connection.send(content: packet, completion: .idempotent)
}
