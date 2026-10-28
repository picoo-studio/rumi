package dev.rumi.protocol

import java.io.ByteArrayInputStream
import kotlin.test.Test
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.test.assertTrue

class ProtocolTest {
    @Test
    fun nameRules() {
        assertTrue(validName("奇犽"))
        assertTrue(validName("a"))
        assertTrue(!validName(""))
        assertTrue(!validName("a b"))
        assertTrue(!validName("a/b"))
        assertTrue(!validName(RUMI))
        assertTrue(!validName("a".repeat(25)))
    }

    @Test
    fun clientJsonMatchesSerde() {
        assertEquals(
            """{"t":"join","name":"ada","token":"secret","agent":false,"editor":false}""",
            encodeClient(ClientMsg.Join("ada", "secret", agent = false, editor = false)),
        )
        assertEquals(
            """{"t":"say","text":"hi","ask":true,"runner":null}""",
            encodeClient(ClientMsg.Say("hi", ask = true, runner = null)),
        )
        assertEquals(
            """{"t":"say","text":"hi","ask":true,"runner":"mac"}""",
            encodeClient(ClientMsg.Say("hi", ask = true, runner = "mac")),
        )
        assertEquals(
            """{"t":"dm","to":"bob","text":"psst","ask":false}""",
            encodeClient(ClientMsg.Dm(to = "bob", text = "psst", ask = false)),
        )
    }

    @Test
    fun frameIsLittleEndianLengthPrefix() {
        val json = """{"t":"say","text":"hi","ask":false,"runner":null}"""
        val frame = encodeFrame(json)
        val body = json.toByteArray(Charsets.UTF_8)
        assertEquals(body.size, frame[0].toInt() and 0xff)
        assertEquals(0, frame[1].toInt())
        assertContentEquals(body, frame.copyOfRange(4, frame.size))
        assertEquals(json, readFrame(ByteArrayInputStream(frame)))
    }

    @Test
    fun shortBodyIsAnErrorAndOversizeIsAnError() {
        val short = byteArrayOf(2, 0, 0, 0, 'x'.code.toByte())
        assertFailsWith<java.io.IOException> { readFrame(ByteArrayInputStream(short)) }
        val huge = ByteArray(4)
        val len = MAX_FRAME + 1
        huge[0] = (len and 0xff).toByte()
        huge[1] = (len ushr 8 and 0xff).toByte()
        huge[2] = (len ushr 16 and 0xff).toByte()
        huge[3] = (len ushr 24 and 0xff).toByte()
        val err = assertFailsWith<java.io.IOException> { readFrame(ByteArrayInputStream(huge)) }
        assertEquals("frame too big", err.message)
    }

    @Test
    fun serverObjectsRoundTrip() {
        val prog = decodeServer(
            """{"t":"prog","job_id":"j","scope":"room","asker":"pixel","runner":"mac","to":null,"phase":"thinking","text":"正在想","ts":2}""",
        )
        val parsed = assertIs<ServerMsg.Prog>(prog)
        assertEquals("j", parsed.jobId)
        assertEquals(Scope.Room, parsed.scope)
        assertEquals(Phase.Thinking, parsed.phase)
        assertEquals("正在想", parsed.text)
        assertNull(parsed.to)

        val unknownPhase = assertIs<ServerMsg.Prog>(
            decodeServer(
                """{"t":"prog","job_id":"j","scope":"room","asker":"a","runner":"b","to":null,"phase":"nope","text":"x","ts":1}""",
            ),
        )
        assertEquals(Phase.Other, unknownPhase.phase)

        assertNull(decodeServer("""{"t":"not-a-message"}"""))

        val ok = assertIs<ServerMsg.Ok>(
            decodeServer(
                """{"t":"ok","name":"pixel","peers":["mac","pixel"],"agents":["mac"],"room":[{"t":"msg","id":"1","scope":"room","from":"mac","to":null,"text":"yo","ts":5}],"dm":[]}""",
            ),
        )
        assertEquals(listOf("mac"), ok.agents)
        val hist = assertIs<Hist.Msg>(ok.room.single())
        assertEquals("yo", hist.text)

        val presence = assertIs<ServerMsg.Presence>(
            decodeServer("""{"t":"presence","peers":["pixel"]}"""),
        )
        assertEquals(emptyList(), presence.agents)
    }
}
