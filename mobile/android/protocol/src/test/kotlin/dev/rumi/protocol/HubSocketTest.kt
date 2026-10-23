package dev.rumi.protocol

import java.io.File
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs
import kotlin.test.assertTrue

/**
 * Speaks the real hub. Returns without failing when `target/debug/rumi`
 * has not been built yet (`cargo build`).
 */
class HubSocketTest {
    @Test
    fun joinAndSay() {
        val bin = rumiBinary()
        if (!bin.canExecute()) {
            println("SKIP joinAndSay: build rumi first (${bin.path})")
            return
        }
        val data = File(System.getProperty("java.io.tmpdir"), "rumi-kt-${System.nanoTime()}")
        data.mkdirs()
        val pool = Executors.newSingleThreadExecutor()
        val proc = ProcessBuilder(
            bin.absolutePath,
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--token",
            "secret",
            "--data",
            data.absolutePath,
        ).redirectErrorStream(true).start()
        try {
            val banner = pool.submit<String> {
                proc.inputStream.bufferedReader().readLine()
            }.get(5, TimeUnit.SECONDS)
            assertTrue(banner.startsWith("rumi hub "), banner)
            val port = banner.substringAfterLast(':').toInt()
            Socket().use { sock ->
                sock.tcpNoDelay = true
                sock.soTimeout = 3_000
                sock.connect(InetSocketAddress("127.0.0.1", port), 3_000)
                val out = sock.getOutputStream()
                val input = sock.getInputStream()
                out.write(
                    encodeFrame(
                        encodeClient(ClientMsg.Join("pixel", "secret", agent = false, editor = false)),
                    ),
                )
                out.flush()
                val ok = assertIs<ServerMsg.Ok>(decodeServer(readFrame(input)!!))
                assertEquals("pixel", ok.name)
                assertTrue("pixel" !in ok.agents)
                assertIs<ServerMsg.Presence>(decodeServer(readFrame(input)!!))
                out.write(
                    encodeFrame(encodeClient(ClientMsg.Say("hello", ask = false, runner = null))),
                )
                out.flush()
                val msg = assertIs<ServerMsg.Msg>(decodeServer(readFrame(input)!!))
                assertEquals("pixel", msg.from)
                assertEquals("hello", msg.text)
                assertEquals(Scope.Room, msg.scope)
            }
        } finally {
            pool.shutdownNow()
            proc.destroy()
            if (!proc.waitFor(2, TimeUnit.SECONDS)) proc.destroyForcibly()
            data.deleteRecursively()
        }
    }

    private fun rumiBinary(): File {
        val fromEnv = System.getenv("RUMI_BIN")
        if (!fromEnv.isNullOrBlank()) return File(fromEnv)
        var dir = File(System.getProperty("user.dir")).canonicalFile
        repeat(6) {
            val candidate = File(dir, "target/debug/rumi")
            if (candidate.canExecute()) return candidate
            dir = dir.parentFile ?: return candidate
        }
        return File("target/debug/rumi")
    }
}
