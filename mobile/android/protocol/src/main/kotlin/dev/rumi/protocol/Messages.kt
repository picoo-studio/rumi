@file:OptIn(kotlinx.serialization.ExperimentalSerializationApi::class)

package dev.rumi.protocol

import kotlinx.serialization.KSerializer
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.SerializationException
import kotlinx.serialization.descriptors.PrimitiveKind
import kotlinx.serialization.descriptors.PrimitiveSerialDescriptor
import kotlinx.serialization.encoding.Decoder
import kotlinx.serialization.encoding.Encoder
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonClassDiscriminator
import kotlinx.serialization.json.JsonNamingStrategy

/**
 * JSON object tagged with `t`, field names snake_case, matching serde on
 * `ClientMsg` / `ServerMsg` / `Hist`. Unknown object tags are skipped by
 * [decodeServer]. Unknown [Phase] values become [Phase.Other].
 */
val RumiJson = Json {
    encodeDefaults = true
    ignoreUnknownKeys = true
    classDiscriminator = "t"
    namingStrategy = JsonNamingStrategy.SnakeCase
}

const val RUMI = "rumi-bot"

/** Hub rule: 1–24 Unicode scalars, no whitespace, no `/`, no bot name or alias. */
fun validName(name: String): Boolean {
    if (name == RUMI || name == "rumi" || name == "copilot") return false
    var count = 0
    var i = 0
    while (i < name.length) {
        val cp = name.codePointAt(i)
        if (Character.isWhitespace(cp) || cp == '/'.code) return false
        count += 1
        i += Character.charCount(cp)
        if (count > 24) return false
    }
    return count >= 1
}

@Serializable
enum class Scope {
    @SerialName("room")
    Room,

    @SerialName("dm")
    Dm,
}

@Serializable(with = PhaseSerializer::class)
enum class Phase(val wire: String) {
    Thinking("thinking"),
    Streaming("streaming"),
    Replace("replace"),
    Note("note"),
    Pulse("pulse"),
    Done("done"),
    Error("error"),
    Other(""),
    ;

    companion object {
        fun fromWire(raw: String): Phase = entries.firstOrNull { it.wire == raw } ?: Other
    }
}

object PhaseSerializer : KSerializer<Phase> {
    override val descriptor = PrimitiveSerialDescriptor("Phase", PrimitiveKind.STRING)

    override fun serialize(encoder: Encoder, value: Phase) {
        encoder.encodeString(if (value == Phase.Other) "other" else value.wire)
    }

    override fun deserialize(decoder: Decoder): Phase = Phase.fromWire(decoder.decodeString())
}

@Serializable
data class Line(
    val from: String,
    val text: String,
)

@JsonClassDiscriminator("t")
@Serializable
sealed class ClientMsg {
    @Serializable
    @SerialName("join")
    data class Join(
        val name: String,
        val token: String,
        val agent: Boolean = false,
        val editor: Boolean = false,
    ) : ClientMsg()

    @Serializable
    @SerialName("say")
    data class Say(
        val text: String,
        val ask: Boolean,
        val runner: String? = null,
    ) : ClientMsg()

    @Serializable
    @SerialName("dm")
    data class Dm(
        val to: String,
        val text: String,
        val ask: Boolean,
    ) : ClientMsg()
}

@JsonClassDiscriminator("t")
@Serializable
sealed class ServerMsg {
    @Serializable
    @SerialName("ok")
    data class Ok(
        val name: String,
        val peers: List<String>,
        val agents: List<String> = emptyList(),
        val room: List<Hist> = emptyList(),
        val dm: List<Hist> = emptyList(),
    ) : ServerMsg()

    @Serializable
    @SerialName("err")
    data class Err(
        val message: String,
    ) : ServerMsg()

    @Serializable
    @SerialName("presence")
    data class Presence(
        val peers: List<String>,
        val agents: List<String> = emptyList(),
    ) : ServerMsg()

    @Serializable
    @SerialName("name")
    data class Name(
        val name: String,
    ) : ServerMsg()

    @Serializable
    @SerialName("sys")
    data class Sys(
        val text: String,
        val ts: Long,
    ) : ServerMsg()

    @Serializable
    @SerialName("msg")
    data class Msg(
        val id: String,
        val scope: Scope,
        val from: String,
        val to: String? = null,
        val text: String,
        val ts: Long,
    ) : ServerMsg()

    @Serializable
    @SerialName("job")
    data class Job(
        val jobId: String,
        val scope: Scope,
        val asker: String,
        val to: String? = null,
        val text: String,
        val transcript: List<Line> = emptyList(),
        val edit: Boolean = false,
        val rumi: Boolean = false,
        val voice: String = "",
        val prior: String = "",
    ) : ServerMsg()

    @Serializable
    @SerialName("prog")
    data class Prog(
        val jobId: String,
        val scope: Scope,
        val asker: String,
        val runner: String,
        val to: String? = null,
        val phase: Phase,
        val text: String,
        val ts: Long,
    ) : ServerMsg()
}

@JsonClassDiscriminator("t")
@Serializable
sealed class Hist {
    @Serializable
    @SerialName("sys")
    data class Sys(
        val text: String,
        val ts: Long,
    ) : Hist()

    @Serializable
    @SerialName("msg")
    data class Msg(
        val id: String,
        val scope: Scope,
        val from: String,
        val to: String? = null,
        val text: String,
        val ts: Long,
    ) : Hist()

    @Serializable
    @SerialName("prog")
    data class Prog(
        val jobId: String,
        val scope: Scope,
        val asker: String,
        val runner: String,
        val to: String? = null,
        val phase: Phase,
        val text: String,
        val ts: Long,
    ) : Hist()
}

fun encodeClient(msg: ClientMsg): String = RumiJson.encodeToString(ClientMsg.serializer(), msg)

/**
 * Decode one server object. Returns null for a tag this build does not know.
 * The frame was already consumed, so the caller keeps reading.
 */
fun decodeServer(json: String): ServerMsg? =
    try {
        RumiJson.decodeFromString(ServerMsg.serializer(), json)
    } catch (_: SerializationException) {
        null
    }
