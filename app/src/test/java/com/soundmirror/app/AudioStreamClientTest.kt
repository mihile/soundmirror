package com.soundmirror.app

import android.media.AudioTrack
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.json.JSONObject
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.RealObject
import org.robolectric.shadows.ShadowAudioTrack
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34], manifest = Config.NONE, shadows = [RecordingAudioTrack::class])
class AudioStreamClientTest {
    private val loopback = InetAddress.getByName("127.0.0.1")

    @Test fun directConnectionPlaysPacketsAtTheirWireRateThroughDeviceChanges() {
        RecordingAudioTrack.writes.clear()
        DatagramSocket(0, loopback).use { sender ->
            withClient { client ->
                client.connect(device(sender), StreamSettings(codec = AudioCodec.Pcm16, prebufferPackets = 2))
                val port = awaitConnect(sender, "PCM16").getInt("audioPort")
                val incomplete = pcmPacket(0, 32000, shortArrayOf(1, -1))
                ByteBuffer.wrap(incomplete).putShort(14, 320)
                sender.send(DatagramPacket(incomplete, incomplete.size, loopback, port))
                var seq = 0
                for (rate in listOf(48000, 24000, 44100)) {
                    val frames = rate / 200
                    val expected = List(4) {
                        val marker = ++seq
                        val pcm = ShortArray(frames * 2) {
                            if (it % 2 == 0) marker.toShort() else (-marker).toShort()
                        }
                        val bytes = pcmPacket(seq, rate, pcm, legacy = rate == 44100)
                        sender.send(DatagramPacket(bytes, bytes.size, loopback, port))
                        pcm
                    }
                    for (pcm in expected) {
                        val write = checkNotNull(RecordingAudioTrack.writes.poll(5, TimeUnit.SECONDS)) {
                            "No decoded audio at $rate Hz"
                        }
                        assertEquals(rate, write.first)
                        assertArrayEquals(pcm, write.second)
                    }
                }
            }
        }
    }

    @Test fun reconnectAndCodecChangesUseTheCurrentControlPort() {
        DatagramSocket(0, loopback).use { first ->
            DatagramSocket(0, loopback).use { second ->
                withClient { client ->
                    val pcm = StreamSettings(codec = AudioCodec.Pcm16)
                    client.connect(device(first), pcm)
                    awaitConnect(first, "PCM16")
                    client.disconnect()
                    client.connect(device(first), pcm)
                    client.connect(device(second), pcm)
                    repeat(3) { awaitConnect(second, "PCM16") }

                    client.updateSettings(pcm.copy(codec = AudioCodec.Opus, opusBitrateKbps = 128))
                    val change = awaitConnect(second, "OPUS", timeoutMs = 1500)
                    assertEquals(128, change.getInt("opusBitrate"))
                }
            }
        }
    }

    @Test fun disconnectDuringAnAudioWriteKeepsTheUiDisconnected() = runBlocking {
        val writing = CountDownLatch(1)
        val finishWrite = CountDownLatch(1)
        DatagramSocket(0, loopback).use { sender ->
            withClient { client ->
                val observer = launch(start = CoroutineStart.UNDISPATCHED) { client.stats.collect {} }
                RecordingAudioTrack.beforeWrite = {
                    writing.countDown()
                    check(finishWrite.await(5, TimeUnit.SECONDS))
                }
                try {
                    client.connect(device(sender), StreamSettings(codec = AudioCodec.Pcm16, prebufferPackets = 2))
                    val port = awaitConnect(sender, "PCM16").getInt("audioPort")
                    val bytes = pcmPacket(1, 48000, ShortArray(960) { 100 })
                    sender.send(DatagramPacket(bytes, bytes.size, loopback, port))
                    assertTrue(writing.await(5, TimeUnit.SECONDS))
                    client.disconnect()
                    finishWrite.countDown()
                    awaitMessage(sender, 5000) { it == "SM_DISCONNECT" }
                    assertFalse(client.stats.value.connected)
                } finally {
                    finishWrite.countDown()
                    RecordingAudioTrack.beforeWrite = null
                    observer.cancel()
                }
            }
        }
    }

    private fun device(sender: DatagramSocket) =
        DiscoveredDevice("PC", "127.0.0.1", sender.localPort, 44100, 2, 0L)

    private fun withClient(test: (AudioStreamClient) -> Unit) {
        val parent = Job()
        val client = AudioStreamClient(RuntimeEnvironment.getApplication(), CoroutineScope(parent + Dispatchers.Default))
        try {
            test(client)
        } finally {
            client.disconnect()
            runBlocking { parent.cancelAndJoin() }
        }
    }

    private fun awaitConnect(sender: DatagramSocket, codec: String, timeoutMs: Int = 5000): JSONObject {
        val message = awaitMessage(sender, timeoutMs) {
            it.startsWith("SM_CONNECT ") && JSONObject(it.removePrefix("SM_CONNECT ")).getString("codec") == codec
        }
        return JSONObject(message.removePrefix("SM_CONNECT "))
    }

    private fun awaitMessage(sender: DatagramSocket, timeoutMs: Int, matches: (String) -> Boolean): String {
        val packet = DatagramPacket(ByteArray(512), 512)
        val deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs.toLong())
        while (System.nanoTime() < deadline) {
            val remainingMs = TimeUnit.NANOSECONDS.toMillis(deadline - System.nanoTime())
            sender.soTimeout = remainingMs.coerceAtLeast(1).toInt()
            packet.length = packet.data.size
            sender.receive(packet)
            val message = String(packet.data, 0, packet.length, Charsets.UTF_8)
            if (matches(message)) return message
        }
        error("No matching control message on port ${sender.localPort}")
    }

    private fun pcmPacket(seq: Int, rate: Int, pcm: ShortArray, legacy: Boolean = false): ByteArray {
        val payloadBytes = pcm.size * 2
        val headerBytes = if (legacy) 27 else 28
        val magic = if (legacy) "SMA1" else "SMA2"
        return ByteBuffer.allocate(headerBytes + payloadBytes).apply {
            put(magic.toByteArray(Charsets.US_ASCII))
            if (!legacy) put(0)
            putInt(seq)
            putInt(rate)
            put(2)
            putShort((pcm.size / 2).toShort())
            putInt(payloadBytes)
            putLong(seq * 5_000_000L)
            order(ByteOrder.LITTLE_ENDIAN)
            asShortBuffer().put(pcm)
        }.array()
    }
}

// The JVM has no Android audio output. Capture exactly what the production
// short-array write sends to AudioTrack, including the track's configured rate.
@Implements(AudioTrack::class)
class RecordingAudioTrack : ShadowAudioTrack() {
    @RealObject private lateinit var track: AudioTrack

    @Implementation
    protected fun write(data: ShortArray, offset: Int, size: Int, writeMode: Int): Int {
        beforeWrite?.invoke()
        writes.add(track.format.sampleRate to data.copyOfRange(offset, offset + size))
        return size
    }

    companion object {
        @Volatile var beforeWrite: (() -> Unit)? = null
        val writes = LinkedBlockingQueue<Pair<Int, ShortArray>>()
    }
}
