package dev.rumi.android

import androidx.compose.foundation.background
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.rumi.protocol.Live
import dev.rumi.protocol.Phase
import dev.rumi.protocol.Row
import kotlinx.coroutines.delay

private val Ink = Color(0xFF14151C)
private val Panel = Color(0xFF1C1D27)
private val Accent = Color(0xFFBA9AFF)
private val Mention = Color(0xFF5AAAFF)
private val You = Color(0xFF7ED6A8)
private val Mist = Color(0xFFA8AAB2)
private val Dim = Color(0xFF80808C)
private val Err = Color(0xFFE87070)
private val Online = Color(0xFF48C774)
private val Rule = Color(0xFFBD93F9)

private val Spin = arrayOf("⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏")

@Composable
fun RumiApp(model: RoomViewModel = viewModel()) {
    MaterialTheme(
        colorScheme = darkColorScheme(
            primary = Accent,
            onPrimary = Ink,
            background = Ink,
            surface = Panel,
            onBackground = Color.White,
            onSurface = Color.White,
            error = Err,
        ),
    ) {
        Surface(modifier = Modifier.fillMaxSize(), color = Ink) {
            when (model.ui.screen) {
                Screen.Connect -> ConnectScreen(model)
                Screen.Room -> RoomScreen(model)
            }
        }
    }
}

@Composable
private fun ConnectScreen(model: RoomViewModel) {
    val ui = model.ui
    Column(
        modifier = Modifier
            .fillMaxSize()
            .statusBarsPadding()
            .navigationBarsPadding()
            .imePadding()
            .padding(horizontal = 24.dp, vertical = 20.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text("rumi", color = Accent, fontSize = 40.sp, fontFamily = FontFamily.Monospace)
        Text(
            "Chat with the room on your Mac. Copilot and edit stay on the desktop client.",
            color = Mist,
            fontSize = 15.sp,
        )
        Spacer(Modifier.height(8.dp))
        Field("Host", ui.host, "192.168.1.10") { model.editHost(it) }
        Field("Port", ui.port, "8787", KeyboardType.Number) { model.editPort(it) }
        Field("Token", ui.token, "shared secret, if the hub has one") { model.editToken(it) }
        Field("Name", ui.name, "pixel") { model.editName(it) }
        ui.error?.let { Text(it, color = Err) }
        Button(
            onClick = model::connect,
            enabled = !ui.busy,
            modifier = Modifier.fillMaxWidth().height(52.dp),
        ) {
            if (ui.busy) {
                CircularProgressIndicator(
                    modifier = Modifier.size(18.dp),
                    strokeWidth = 2.dp,
                    color = Ink,
                )
            } else {
                Text("Connect")
            }
        }
    }
}

@Composable
private fun Field(
    label: String,
    value: String,
    hint: String,
    keyboard: KeyboardType = KeyboardType.Text,
    onChange: (String) -> Unit,
) {
    OutlinedTextField(
        value = value,
        onValueChange = onChange,
        label = { Text(label) },
        placeholder = { Text(hint, color = Dim) },
        singleLine = true,
        keyboardOptions = KeyboardOptions(keyboardType = keyboard),
        modifier = Modifier.fillMaxWidth(),
    )
}

@Composable
private fun RoomScreen(model: RoomViewModel) {
    val ui = model.ui
    val list = rememberLazyListState()
    LaunchedEffect(ui.rows.size) {
        if (ui.rows.isNotEmpty()) list.animateScrollToItem(ui.rows.lastIndex)
    }
    Column(
        modifier = Modifier
            .fillMaxSize()
            .statusBarsPadding()
            .imePadding(),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text(ui.selfName.ifEmpty { "rumi" }, color = Accent, fontFamily = FontFamily.Monospace)
                Text("${ui.host}:${ui.port}", color = Dim, fontSize = 12.sp)
            }
            TextButton(onClick = model::disconnect) { Text("Leave", color = Mist) }
        }
        Presence(ui.peers, ui.agents, ui.runner, ui.ask, model::pickRunner)
        ui.banner?.let {
            Text(
                it,
                color = Err,
                modifier = Modifier.padding(horizontal = 16.dp, vertical = 4.dp),
                fontSize = 13.sp,
            )
        }
        if (ui.rows.isEmpty()) {
            Box(Modifier.weight(1f).fillMaxWidth().padding(24.dp), contentAlignment = Alignment.Center) {
                Text(
                    "Say something. Ask sends it to an online copilot. This phone does not run one.",
                    color = Dim,
                )
            }
        } else {
            LazyColumn(
                state = list,
                modifier = Modifier.weight(1f).fillMaxWidth(),
                contentPadding = androidx.compose.foundation.layout.PaddingValues(horizontal = 16.dp, vertical = 8.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                items(ui.rows, key = { it.key() }) { row ->
                    Bubble(row, ui.selfName)
                }
            }
        }
        Composer(model)
    }
}

@Composable
private fun Presence(
    peers: List<String>,
    agents: List<String>,
    runner: String?,
    ask: Boolean,
    onPick: (String) -> Unit,
) {
    val names = (peers + agents).distinct()
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .horizontalScroll(rememberScrollState())
            .padding(horizontal = 16.dp, vertical = 4.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        if (names.isEmpty()) {
            Text("just you", color = Dim, fontSize = 13.sp)
        }
        names.forEach { name ->
            val agent = name in agents
            val selected = ask && name == runner
            Surface(
                shape = RoundedCornerShape(20.dp),
                color = if (selected) Rule.copy(alpha = 0.28f) else Panel,
                onClick = { if (agent) onPick(name) },
            ) {
                Text(
                    text = if (agent) "$name · copilot" else name,
                    color = if (agent) Online else Mist,
                    fontSize = 13.sp,
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                )
            }
        }
    }
}

@Composable
private fun Bubble(row: Row, self: String) {
    when (row) {
        is Row.Sys -> Text(
            row.text,
            color = Dim,
            fontSize = 13.sp,
            modifier = Modifier.fillMaxWidth(),
        )
        is Row.Note -> Text(
            "${row.runner} · ${row.text}",
            color = Mist,
            fontSize = 14.sp,
        )
        is Row.Chat -> ChatBubble(row.from, row.text, mine = row.from == self, tint = null)
        is Row.Job -> LiveBubble(row.live, self)
    }
}

@Composable
private fun LiveBubble(live: Live, self: String) {
    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
        if (live.running) {
            val status = when (live.phase) {
                Phase.Thinking -> live.status.ifBlank { "thinking" }
                Phase.Streaming -> live.status.ifBlank { "streaming" }
                Phase.Pulse -> live.pulse.ifBlank { "…" }
                else -> live.status
            }
            Text(
                "${spinner()}  ${live.runner} · $status",
                color = Mention,
                fontFamily = FontFamily.Monospace,
                fontSize = 14.sp,
            )
            if (live.pulse.isNotEmpty() && live.phase != Phase.Pulse) {
                Text(live.pulse, color = Dim, fontSize = 13.sp, modifier = Modifier.padding(start = 22.dp))
            }
            if (live.body.isNotEmpty()) {
                Text(live.body, color = Color.White, fontSize = 16.sp)
            }
        } else if (live.phase == Phase.Error) {
            ChatBubble(live.runner, live.body, mine = live.runner == self, tint = Err)
        } else {
            ChatBubble(live.runner, live.body, mine = live.runner == self, tint = null)
        }
    }
}

@Composable
private fun ChatBubble(from: String, text: String, mine: Boolean, tint: Color?) {
    Column(
        modifier = Modifier.fillMaxWidth(),
        horizontalAlignment = if (mine) Alignment.End else Alignment.Start,
    ) {
        Text(from, color = if (mine) You else Mention, fontSize = 12.sp)
        Text(text, color = tint ?: Color.White, fontSize = 16.sp)
    }
}

@Composable
private fun spinner(): String {
    var tick by remember { mutableIntStateOf(0) }
    LaunchedEffect(Unit) {
        while (true) {
            delay(80)
            tick = (tick + 1) % Spin.size
        }
    }
    return Spin[tick]
}

@Composable
private fun Composer(model: RoomViewModel) {
    val ui = model.ui
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .background(Panel)
            .navigationBarsPadding()
            .padding(horizontal = 12.dp, vertical = 8.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text("Ask", color = if (ui.ask) Accent else Mist)
            Spacer(Modifier.width(8.dp))
            Switch(checked = ui.ask, onCheckedChange = model::toggleAsk)
            if (ui.ask) {
                Spacer(Modifier.width(12.dp))
                Text(
                    ui.runner?.let { "→ $it" } ?: "pick a copilot above",
                    color = if (ui.runner == null) Dim else Online,
                    fontSize = 13.sp,
                )
            }
        }
        Row(verticalAlignment = Alignment.CenterVertically) {
            OutlinedTextField(
                value = ui.draft,
                onValueChange = model::editDraft,
                modifier = Modifier.weight(1f),
                placeholder = { Text(if (ui.ask) "Ask the copilot" else "Say", color = Dim) },
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                keyboardActions = KeyboardActions(onSend = { model.send() }),
                maxLines = 4,
            )
            Spacer(Modifier.width(8.dp))
            Button(onClick = model::send, modifier = Modifier.height(52.dp)) { Text("Send") }
        }
    }
}
