package dev.rumi.android

import dev.rumi.protocol.ClientMsg
import dev.rumi.protocol.ServerMsg
import dev.rumi.protocol.decodeServer
import dev.rumi.protocol.encodeClient
import dev.rumi.protocol.encodeFrame
import dev.rumi.protocol.readFrame
import java.io.IOException
import java.net.InetSocketAddress
import java.net.Socket
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.channels.awaitClose
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.callbackFlow
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * Chat-only TCP session.
 *
 * TODO: Replace this Kotlin TCP+JSON client with UniFFI bindings over
 * `rumi-core`'s `client::Client` once an Android NDK build is wired up.
 * Keep the frames identical: 4-byte little-endian length, then one JSON
 * object tagged with `t`. Join stays `agent = false`, `editor = false`.
 * Do not port Copilot into the phone.
 */
class HubSession private constructor(
    private val socket: Socket,
    private val outgoing: Channel<ByteArray>,
    private val scope: CoroutineScope,
    val messages: Flow<ServerMsg>,
) {
    fun say(text: String, ask: Boolean, runner: String?) {
        send(
            ClientMsg.Say(
                text = text,
                ask = ask,
                runner = runner?.takeIf { it.isNotEmpty() },
            ),
        )
    }

    fun close() {
        stop()
    }

    private fun send(msg: ClientMsg) {
        outgoing.trySend(encodeFrame(encodeClient(msg)))
    }

    private fun stop() {
        outgoing.close()
        scope.coroutineContext[Job]?.cancel()
        try {
            socket.close()
        } catch (_: IOException) {
        }
    }

    companion object {
        suspend fun open(host: String, port: Int, name: String, token: String): HubSession =
            withContext(Dispatchers.IO) {
                val socket = Socket()
                try {
                    socket.tcpNoDelay = true
                    socket.connect(InetSocketAddress(host, port), 8_000)
                    val output = socket.getOutputStream()
                    val input = socket.getInputStream()
                    val outgoing = Channel<ByteArray>(Channel.UNLIMITED)
                    val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
                    scope.launch {
                        try {
                            for (frame in outgoing) {
                                output.write(frame)
                                output.flush()
                            }
                        } catch (_: IOException) {
                            socket.close()
                        }
                    }
                    outgoing.send(
                        encodeFrame(
                            encodeClient(
                                ClientMsg.Join(
                                    name = name.trim(),
                                    token = token,
                                    agent = false,
                                    editor = false,
                                ),
                            ),
                        ),
                    )
                    val messages = callbackFlow {
                        try {
                            while (isActive) {
                                val json = readFrame(input) ?: break
                                val msg = decodeServer(json) ?: continue
                                send(msg)
                            }
                            close()
                        } catch (e: Throwable) {
                            close(e)
                        } finally {
                            outgoing.close()
                            scope.coroutineContext[Job]?.cancel()
                            try {
                                socket.close()
                            } catch (_: IOException) {
                            }
                        }
                        awaitClose { socket.close() }
                    }.flowOn(Dispatchers.IO)
                    HubSession(socket, outgoing, scope, messages)
                } catch (e: Throwable) {
                    socket.close()
                    throw e
                }
            }
    }
}
