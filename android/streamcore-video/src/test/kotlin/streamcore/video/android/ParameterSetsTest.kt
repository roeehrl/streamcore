package streamcore.video.android

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/**
 * The picture size from HEVC parameter sets. The SPS fixtures are libx265 output for a
 * `testsrc` picture of the stated size (only the SPS bytes, emulation prevention included);
 * the rest are written bit by bit to reach the branches an encoder rarely takes.
 */
class ParameterSetsTest {
    @Test
    fun hevcSizeFromEncoderSps() {
        assertEquals(3840 to 2160, HevcSps.size(hex(SPS_3840X2160)))
        // Coded as 1920x1088 with a conformance window of 4 chroma rows (8 luma rows).
        assertEquals(1920 to 1080, HevcSps.size(hex(SPS_1920X1080)))
        assertEquals(2732 to 2048, HevcSps.size(hex(SPS_2732X2048)))
    }

    @Test
    fun hevcSizeWithSubLayers() {
        // sps_max_sub_layers_minus1 = 2 (three temporal layers): sub-layer flags and padding.
        assertEquals(1920 to 1080, HevcSps.size(hex(SPS_1920X1080_SUB_LAYERS)))
    }

    @Test
    fun hevcSizeScalesTheWindowByChromaFormat() {
        // 4:2:2: SubWidthC 2, SubHeightC 1 (1366x766 is coded as 1368x768).
        assertEquals(1366 to 766, HevcSps.size(hex(SPS_1366X766_422)))
        // 4:4:4: SubWidthC 1, SubHeightC 1 (1366x768 is coded as 1368x768).
        assertEquals(1366 to 768, HevcSps.size(hex(SPS_1366X768_444)))
    }

    @Test
    fun hevcSizeWithSubLayerProfilesAndLevels() {
        // Four sub-layers whose profile and level blocks are present in every combination.
        val sps = sps(
            subLayers = listOf(true to true, false to true, true to false),
            chromaFormat = 2,
            width = 2736,
            height = 2048,
            window = intArrayOf(0, 2, 0, 1),
        )
        assertEquals(2732 to 2047, HevcSps.size(sps))
    }

    @Test
    fun hevcSizeWithSeparateColourPlanes() {
        // ChromaArrayType 0: the window counts luma samples.
        val sps = sps(
            chromaFormat = 3,
            separatePlanes = true,
            width = 1928,
            height = 1088,
            window = intArrayOf(4, 4, 0, 8),
        )
        assertEquals(1920 to 1080, HevcSps.size(sps))
        val mono = sps(chromaFormat = 0, width = 648, height = 488, window = intArrayOf(0, 8, 0, 8))
        assertEquals(640 to 480, HevcSps.size(mono))
    }

    @Test
    fun hevcSizeOfACutShortSpsIsNull() {
        val sps = hex(SPS_3840X2160)
        assertNull(HevcSps.size(sps.copyOfRange(0, 14)))
        assertNull(HevcSps.size(ByteArray(0)))
        // A width of 0 is not a picture.
        assertNull(HevcSps.size(sps(chromaFormat = 1, width = 0, height = 1080)))
    }

    @Test
    fun hvcCRecordTakesTheSizeFromItsSps() {
        val parameters = ParameterSets.fromHvcC(hvcC(VPS_3840X2160, SPS_3840X2160, PPS_3840X2160))!!
        assertEquals(3840, parameters.width)
        assertEquals(2160, parameters.height)
        val start = byteArrayOf(0, 0, 0, 1)
        assertArrayEquals(
            start + hex(VPS_3840X2160) + start + hex(SPS_3840X2160) + start + hex(PPS_3840X2160),
            parameters.csd.single(),
        )
        // Half an 8-bit 4:2:0 picture: more than the 2 MiB floor at 4K.
        assertEquals(3840 * 2160 * 3 / 4, parameters.maxInputSize)
    }

    @Test
    fun hvcCRecordWithAnUnreadableSpsFallsBackTo1080p() {
        val parameters = ParameterSets.fromHvcC(hvcC(VPS_3840X2160, SPS_3840X2160.substring(0, 28), PPS_3840X2160))!!
        assertEquals(1920 to 1080, parameters.width to parameters.height)
        assertEquals(ParameterSets.MIN_INPUT_SIZE, parameters.maxInputSize)
    }

    private fun hvcC(vararg units: String): ByteArray {
        // The 22 fixed bytes are not read for the csd; configurationVersion 1, the rest zero.
        var record = byteArrayOf(1) + ByteArray(21) + byteArrayOf(units.size.toByte())
        for (unit in units) {
            val nal = hex(unit)
            val type = (nal[0].toInt() shr 1) and 0x3f
            record += byteArrayOf(
                (0x80 or type).toByte(),
                0,
                1,
                (nal.size shr 8).toByte(),
                nal.size.toByte(),
            ) + nal
        }
        return record
    }

    /** An SPS NAL unit up to the conformance window and a few fields after it. */
    private fun sps(
        subLayers: List<Pair<Boolean, Boolean>> = emptyList(),
        chromaFormat: Int,
        separatePlanes: Boolean = false,
        width: Int,
        height: Int,
        window: IntArray? = null,
    ): ByteArray {
        val w = BitWriter()
        w.bits(0, 4) // sps_video_parameter_set_id
        w.bits(subLayers.size, 3)
        w.bits(1, 1) // sps_temporal_id_nesting_flag
        // General profile: space 0, tier 0, Main (1), compatibility Main, then the
        // progressive/frame-only flags and zeros: 88 bits; level 5.1 (153).
        w.bits(1, 8)
        w.bits(0x60000000, 32)
        w.bits(0x9, 4)
        w.bits(0, 31); w.bits(0, 13)
        w.bits(153, 8)
        for ((profile, level) in subLayers) {
            w.bits(if (profile) 1 else 0, 1)
            w.bits(if (level) 1 else 0, 1)
        }
        if (subLayers.isNotEmpty()) w.bits(0, 2 * (8 - subLayers.size))
        for ((profile, level) in subLayers) {
            if (profile) {
                // Ones and zeros, so reading it at the wrong place gives a wrong size.
                w.bits(0x41, 8)
                repeat(5) { w.bits(0xffff, 16) }
            }
            if (level) w.bits(0xff, 8)
        }
        w.ue(0) // sps_seq_parameter_set_id
        w.ue(chromaFormat)
        if (chromaFormat == 3) w.bits(if (separatePlanes) 1 else 0, 1)
        w.ue(width)
        w.ue(height)
        if (window == null) {
            w.bits(0, 1)
        } else {
            w.bits(1, 1)
            window.forEach { w.ue(it) }
        }
        w.ue(0); w.ue(0) // bit_depth_luma_minus8, bit_depth_chroma_minus8
        w.bits(1, 1) // rbsp_stop_one_bit
        return byteArrayOf(0x42, 0x01) + escape(w.bytes())
    }

    private class BitWriter {
        private val out = java.io.ByteArrayOutputStream()
        private var current = 0
        private var count = 0

        fun bits(value: Int, n: Int) {
            for (i in n - 1 downTo 0) {
                current = (current shl 1) or ((value ushr i) and 1)
                if (++count == 8) {
                    out.write(current)
                    current = 0
                    count = 0
                }
            }
        }

        fun ue(value: Int) {
            val code = value + 1
            val length = 32 - Integer.numberOfLeadingZeros(code)
            bits(0, length - 1)
            bits(code, length)
        }

        fun bytes(): ByteArray {
            if (count > 0) bits(0, 8 - count)
            return out.toByteArray()
        }
    }

    /** Emulation prevention: 0x03 after two zero bytes when the next byte is 0 to 3. */
    private fun escape(rbsp: ByteArray): ByteArray {
        val out = java.io.ByteArrayOutputStream()
        var zeros = 0
        for (b in rbsp) {
            val v = b.toInt() and 0xff
            if (zeros >= 2 && v <= 3) {
                out.write(3)
                zeros = 0
            }
            out.write(v)
            zeros = if (v == 0) zeros + 1 else 0
        }
        return out.toByteArray()
    }

    private fun hex(s: String): ByteArray =
        ByteArray(s.length / 2) { s.substring(2 * it, 2 * it + 2).toInt(16).toByte() }

    private companion object {
        const val VPS_3840X2160 = "40010c01ffff016000000300900000030000030096959809"
        const val SPS_3840X2160 = "420101016000000300900000030000030096a001e020021c596566924caf016808000003000800000300c840"
        const val PPS_3840X2160 = "4401c172b46240"
        const val SPS_1920X1080 = "420101016000000300900000030000030078a003c08010e596566924caf0168080000003008000000c84"
        const val SPS_2732X2048 = "420101016000000300900000030000030096a0015620020077e5959a4932bc05a02000000300200000030321"
        const val SPS_1920X1080_SUB_LAYERS =
            "4201040160000003009000000300000300780000a003c08010e5965652b295964932bc05a02000000300200000030321"
        const val SPS_1366X766_422 = "4201010408000003009d08000003000078b002ac80301d5e5959a4932bc05a020000030002000003003210"
        const val SPS_1366X768_444 = "4201010408000003009e08000003000078900055900603bf2cacd24995e02d010000030001000003001908"
    }
}
