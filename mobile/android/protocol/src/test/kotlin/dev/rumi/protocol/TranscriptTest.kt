package dev.rumi.protocol

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs
import kotlin.test.assertTrue

class TranscriptTest {
    @Test
    fun progPhasesShareOneLiveRowAndNoteStaysSeparate() {
        val room = Transcript()
        room.on(prog(Phase.Thinking, "正在想"))
        room.on(prog(Phase.Streaming, "hel"))
        room.on(prog(Phase.Streaming, "lo"))
        room.on(prog(Phase.Replace, "hello"))
        room.on(prog(Phase.Pulse, "还在"))
        room.on(prog(Phase.Note, "看了一眼", jobId = "note-1"))
        room.on(prog(Phase.Done, "pong"))

        val rows = room.snapshot()
        assertEquals(2, rows.size)
        val live = assertIs<Row.Job>(rows[0]).live
        assertEquals(Phase.Done, live.phase)
        assertEquals("pong", live.body)
        assertEquals("", live.status)
        assertEquals("", live.pulse)
        assertEquals("看了一眼", assertIs<Row.Note>(rows[1]).text)
    }

    @Test
    fun emptyDoneKeepsStreamedBodyAndPulseDoesNotOpenAChatLine() {
        val room = Transcript()
        room.on(prog(Phase.Streaming, "partial"))
        room.on(prog(Phase.Pulse, "tick"))
        val mid = assertIs<Row.Job>(room.snapshot().single()).live
        assertEquals("partial", mid.body)
        assertEquals("tick", mid.pulse)
        assertTrue(mid.running)

        room.on(prog(Phase.Done, ""))
        val done = assertIs<Row.Job>(room.snapshot().single()).live
        assertEquals("partial", done.body)
        assertEquals(Phase.Done, done.phase)
        assertEquals("", done.pulse)
    }

    @Test
    fun historyAndRoomMessagesIgnoreDms() {
        val room = Transcript()
        room.reset(
            listOf(
                Hist.Sys("pixel 进入", 1),
                Hist.Msg("1", Scope.Room, "mac", null, "yo", 5),
                Hist.Msg("2", Scope.Dm, "mac", "pixel", "secret", 6),
                Hist.Prog("j", Scope.Room, "pixel", "mac", null, Phase.Done, "pong", 7),
            ),
        )
        room.on(ServerMsg.Msg("3", Scope.Dm, "mac", "pixel", "nope", 8))
        room.on(ServerMsg.Sys("mac 离开", 9))
        val rows = room.snapshot()
        assertEquals(4, rows.size)
        assertIs<Row.Sys>(rows[0])
        assertEquals("yo", assertIs<Row.Chat>(rows[1]).text)
        assertEquals("pong", assertIs<Row.Job>(rows[2]).live.body)
        assertEquals("mac 离开", assertIs<Row.Sys>(rows[3]).text)
    }

    @Test
    fun unknownPhaseIsIgnored() {
        val room = Transcript()
        room.on(prog(Phase.Other, "x"))
        room.on(prog(Phase.Error, "断线取消"))
        val live = assertIs<Row.Job>(room.snapshot().single()).live
        assertEquals(Phase.Error, live.phase)
        assertEquals("断线取消", live.body)
    }

    private fun prog(phase: Phase, text: String, jobId: String = "job") =
        ServerMsg.Prog(
            jobId = jobId,
            scope = Scope.Room,
            asker = "pixel",
            runner = "mac",
            to = null,
            phase = phase,
            text = text,
            ts = 2,
        )
}
