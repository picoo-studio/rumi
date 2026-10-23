package dev.rumi.protocol

/**
 * Room transcript.
 *
 * Thinking / Streaming / Replace / Pulse update one live row per `job_id`.
 * Streaming appends. Replace overwrites. Pulse is a line under that row, not
 * its own chat line. Note is kept as its own line and does not finish the job.
 * Done and Error finish the live row.
 *
 * The hub does not fan Streaming or Replace out to other clients today. This
 * still applies them, so a frame that does arrive renders the same way the
 * desktop client does.
 *
 * Direct messages are not shown. This screen is the room.
 */
class Transcript {
    private val rows = mutableListOf<Row>()
    private var seq = 0

    fun snapshot(): List<Row> = rows.toList()

    fun reset(room: List<Hist>) {
        rows.clear()
        for (item in room) {
            when (item) {
                is Hist.Sys -> addSys(item.text, item.ts)
                is Hist.Msg -> addChat(item.scope, item.id, item.from, item.text, item.ts)
                is Hist.Prog -> applyProg(
                    scope = item.scope,
                    jobId = item.jobId,
                    asker = item.asker,
                    runner = item.runner,
                    phase = item.phase,
                    text = item.text,
                    ts = item.ts,
                )
            }
        }
    }

    fun on(msg: ServerMsg) {
        when (msg) {
            is ServerMsg.Sys -> addSys(msg.text, msg.ts)
            is ServerMsg.Msg -> addChat(msg.scope, msg.id, msg.from, msg.text, msg.ts)
            is ServerMsg.Prog -> applyProg(
                scope = msg.scope,
                jobId = msg.jobId,
                asker = msg.asker,
                runner = msg.runner,
                phase = msg.phase,
                text = msg.text,
                ts = msg.ts,
            )
            else -> Unit
        }
    }

    private fun addSys(text: String, ts: Long) {
        rows += Row.Sys(key = nextKey(), text = text, ts = ts)
    }

    private fun addChat(scope: Scope, id: String, from: String, text: String, ts: Long) {
        if (scope != Scope.Room) return
        rows += Row.Chat(key = "msg-$id", id = id, from = from, text = text, ts = ts)
    }

    private fun applyProg(
        scope: Scope,
        jobId: String,
        asker: String,
        runner: String,
        phase: Phase,
        text: String,
        ts: Long,
    ) {
        if (scope != Scope.Room || phase == Phase.Other) return
        if (phase == Phase.Note) {
            val kept = text.trim()
            if (kept.isEmpty()) return
            rows += Row.Note(
                key = "note-$jobId-${nextKey()}",
                jobId = jobId,
                runner = runner,
                text = kept,
                ts = ts,
            )
            return
        }
        if (phase == Phase.Pulse) {
            val line = text.trim()
            if (line.isEmpty()) return
            val index = indexOf(jobId)
            if (index >= 0) {
                val live = (rows[index] as Row.Job).live
                rows[index] = Row.Job(live.copy(pulse = line))
            } else {
                rows += Row.Job(
                    Live(
                        jobId = jobId,
                        runner = runner,
                        asker = asker,
                        phase = Phase.Pulse,
                        body = "",
                        status = "",
                        pulse = line,
                        ts = ts,
                    ),
                )
            }
            return
        }
        val index = indexOf(jobId)
        if (index >= 0) {
            rows[index] = Row.Job(update((rows[index] as Row.Job).live, phase, text))
            return
        }
        rows += Row.Job(
            Live(
                jobId = jobId,
                runner = runner,
                asker = asker,
                phase = if (phase == Phase.Replace) Phase.Streaming else phase,
                body = if (phase == Phase.Thinking) "" else text,
                status = if (phase == Phase.Thinking) text else "",
                pulse = "",
                ts = ts,
            ),
        )
    }

    private fun update(live: Live, phase: Phase, text: String): Live =
        when (phase) {
            Phase.Thinking -> live.copy(phase = Phase.Thinking, status = text)
            Phase.Streaming -> live.copy(phase = Phase.Streaming, body = live.body + text)
            Phase.Replace -> live.copy(phase = Phase.Streaming, body = text)
            Phase.Done -> live.copy(
                phase = Phase.Done,
                body = text.ifEmpty { live.body },
                status = "",
                pulse = "",
            )
            Phase.Error -> live.copy(phase = Phase.Error, body = text, status = "", pulse = "")
            else -> live
        }

    private fun indexOf(jobId: String): Int =
        rows.indexOfFirst { it is Row.Job && it.live.jobId == jobId }

    private fun nextKey(): String {
        seq += 1
        return "k$seq"
    }
}

data class Live(
    val jobId: String,
    val runner: String,
    val asker: String,
    val phase: Phase,
    val body: String,
    val status: String,
    val pulse: String,
    val ts: Long,
) {
    val running: Boolean =
        phase == Phase.Thinking || phase == Phase.Streaming || phase == Phase.Pulse
}

sealed class Row {
    data class Sys(val key: String, val text: String, val ts: Long) : Row()

    data class Chat(
        val key: String,
        val id: String,
        val from: String,
        val text: String,
        val ts: Long,
    ) : Row()

    data class Job(val live: dev.rumi.protocol.Live) : Row()

    data class Note(
        val key: String,
        val jobId: String,
        val runner: String,
        val text: String,
        val ts: Long,
    ) : Row()

    fun key(): String =
        when (this) {
            is Sys -> key
            is Chat -> key
            is Job -> live.jobId
            is Note -> key
        }
}
