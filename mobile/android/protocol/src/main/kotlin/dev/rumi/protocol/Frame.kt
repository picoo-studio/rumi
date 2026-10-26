package dev.rumi.protocol

import java.io.IOException
import java.io.InputStream

/** Same cap as `rumi_core::protocol::MAX_FRAME`. */
const val MAX_FRAME = 16 * 1024 * 1024

/**
 * 4-byte little-endian length prefix, then one JSON object.
 * A frame bigger than [MAX_FRAME] is a hard error: the body is not consumed,
 * so the stream cannot be resynced. That matches `rumi_core::wire`.
 */
fun encodeFrame(json: String): ByteArray {
    val body = json.toByteArray(Charsets.UTF_8)
    if (body.size > MAX_FRAME) throw IOException("frame too big")
    val out = ByteArray(4 + body.size)
    val len = body.size
    out[0] = (len and 0xff).toByte()
    out[1] = (len ushr 8 and 0xff).toByte()
    out[2] = (len ushr 16 and 0xff).toByte()
    out[3] = (len ushr 24 and 0xff).toByte()
    body.copyInto(out, destinationOffset = 4)
    return out
}

/**
 * Next JSON body, or null when the socket closes before a length prefix.
 * A short body after a length is an error.
 */
fun readFrame(input: InputStream): String? {
    val lenBuf = readExact(input, 4) ?: return null
    val len = (lenBuf[0].toInt() and 0xff) or
        ((lenBuf[1].toInt() and 0xff) shl 8) or
        ((lenBuf[2].toInt() and 0xff) shl 16) or
        ((lenBuf[3].toInt() and 0xff) shl 24)
    if (len < 0 || len > MAX_FRAME) throw IOException("frame too big")
    val body = readExact(input, len) ?: throw IOException("early eof")
    return body.toString(Charsets.UTF_8)
}

private fun readExact(input: InputStream, n: Int): ByteArray? {
    if (n == 0) return ByteArray(0)
    val buf = ByteArray(n)
    var off = 0
    while (off < n) {
        val read = input.read(buf, off, n - off)
        if (read < 0) {
            if (off == 0) return null
            throw IOException("early eof")
        }
        off += read
    }
    return buf
}
