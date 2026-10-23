package dev.rumi.android

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.rumi.protocol.Row
import dev.rumi.protocol.ServerMsg
import dev.rumi.protocol.Transcript
import dev.rumi.protocol.validName
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch

enum class Screen { Connect, Room }

data class UiState(
    val screen: Screen = Screen.Connect,
    val host: String = "",
    val port: String = "8787",
    val token: String = "",
    val name: String = "",
    val draft: String = "",
    val ask: Boolean = false,
    val runner: String? = null,
    val busy: Boolean = false,
    val error: String? = null,
    val banner: String? = null,
    val selfName: String = "",
    val peers: List<String> = emptyList(),
    val agents: List<String> = emptyList(),
    val rows: List<Row> = emptyList(),
)

class RoomViewModel : ViewModel() {
    var ui by mutableStateOf(UiState())
        private set

    private val transcript = Transcript()
    private var session: HubSession? = null
    private var readLoop: Job? = null
    private var joined = false
    private var generation = 0

    fun editHost(value: String) {
        ui = ui.copy(host = value, error = null)
    }

    fun editPort(value: String) {
        ui = ui.copy(port = value.filter { it.isDigit() }.take(5), error = null)
    }

    fun editToken(value: String) {
        ui = ui.copy(token = value, error = null)
    }

    fun editName(value: String) {
        ui = ui.copy(name = value, error = null)
    }

    fun editDraft(value: String) {
        ui = ui.copy(draft = value)
    }

    fun toggleAsk(on: Boolean) {
        val runner = ui.runner?.takeIf { it in ui.agents } ?: ui.agents.firstOrNull()
        ui = ui.copy(ask = on, runner = if (on) runner else ui.runner, banner = null)
    }

    fun pickRunner(name: String) {
        if (name !in ui.agents) return
        ui = ui.copy(ask = true, runner = name, banner = null)
    }

    fun connect() {
        if (ui.busy) return
        val name = ui.name.trim()
        if (!validName(name)) {
            ui = ui.copy(error = "名字 1-24，不能有空格或 /")
            return
        }
        val host = ui.host.trim()
        if (host.isEmpty()) {
            ui = ui.copy(error = "填 Mac 的局域网地址")
            return
        }
        val port = ui.port.toIntOrNull()
        if (port == null || port !in 1..65535) {
            ui = ui.copy(error = "端口不对")
            return
        }
        val gen = ++generation
        readLoop?.cancel()
        session?.close()
        joined = false
        ui = ui.copy(busy = true, error = null, banner = null)
        readLoop = viewModelScope.launch {
            try {
                val opened = HubSession.open(host, port, name, ui.token)
                if (gen != generation) {
                    opened.close()
                    return@launch
                }
                session = opened
                opened.messages.collect {
                    if (gen == generation) apply(it)
                }
                if (gen != generation) return@launch
                if (joined) {
                    ui = ui.copy(busy = false, banner = "连接断了")
                } else if (ui.error == null) {
                    ui = ui.copy(screen = Screen.Connect, busy = false, error = "连接断了")
                }
            } catch (e: kotlinx.coroutines.CancellationException) {
                throw e
            } catch (e: Exception) {
                if (gen != generation || ui.error != null) return@launch
                ui = ui.copy(
                    screen = Screen.Connect,
                    busy = false,
                    error = e.message?.ifBlank { null } ?: "连不上",
                )
            }
        }
    }

    fun send() {
        val text = ui.draft.trim()
        if (text.isEmpty() || session == null) return
        val runner = ui.runner
        if (ui.ask && (runner.isNullOrBlank() || runner !in ui.agents)) {
            ui = ui.copy(banner = "先点一个在线的 copilot。这台手机不跑 Copilot。")
            return
        }
        session?.say(text, ask = ui.ask, runner = if (ui.ask) runner else null)
        ui = ui.copy(draft = "", banner = null)
    }

    fun disconnect() {
        generation += 1
        readLoop?.cancel()
        session?.close()
        session = null
        joined = false
        transcript.reset(emptyList())
        ui = ui.copy(
            screen = Screen.Connect,
            busy = false,
            banner = null,
            rows = emptyList(),
            peers = emptyList(),
            agents = emptyList(),
            selfName = "",
            runner = null,
        )
    }

    private fun apply(msg: ServerMsg) {
        when (msg) {
            is ServerMsg.Ok -> {
                joined = true
                transcript.reset(msg.room)
                val runner = ui.runner?.takeIf { it in msg.agents } ?: msg.agents.firstOrNull()
                ui = ui.copy(
                    screen = Screen.Room,
                    busy = false,
                    error = null,
                    selfName = msg.name,
                    peers = msg.peers,
                    agents = msg.agents,
                    rows = transcript.snapshot(),
                    runner = runner,
                )
            }
            is ServerMsg.Err -> {
                if (!joined) {
                    session?.close()
                    ui = ui.copy(screen = Screen.Connect, busy = false, error = msg.message)
                } else {
                    ui = ui.copy(banner = msg.message)
                }
            }
            is ServerMsg.Presence -> {
                val runner = ui.runner?.takeIf { it in msg.agents }
                ui = ui.copy(peers = msg.peers, agents = msg.agents, runner = runner)
            }
            is ServerMsg.Name -> ui = ui.copy(selfName = msg.name)
            is ServerMsg.Sys, is ServerMsg.Msg, is ServerMsg.Prog -> {
                transcript.on(msg)
                ui = ui.copy(rows = transcript.snapshot())
            }
            is ServerMsg.Job -> Unit
        }
    }

    override fun onCleared() {
        session?.close()
    }
}
