package audio.litz

import audio.litz.native.Suppression
import audio.litz.ui.VoiceField
import audio.litz.ui.VoicePreferences
import audio.litz.ui.rebaseVoiceDraft
import audio.litz.ui.voiceChangedFields
import org.junit.Assert.assertEquals
import org.junit.Test

class VoiceDraftTest {
    private val before = VoicePreferences()
    private val draft =
        before.copy(suppression = Suppression.RNNOISE, eq = listOf(0, 4, 0), threshold = -30)

    @Test
    fun aChangeListsOnlyTheFieldsThatDiffer() {
        assertEquals(
            setOf(VoiceField.Suppression, VoiceField.EqMid, VoiceField.Threshold),
            voiceChangedFields(before, draft),
        )
    }

    @Test
    fun aConfirmedFieldStopsWaitingAndUnchangedFieldsFollowTheComputer() {
        val reported = before.copy(eq = listOf(0, 4, 0), level = true)
        val (rebased, pending) =
            rebaseVoiceDraft(reported, draft, voiceChangedFields(before, draft))
        assertEquals(setOf(VoiceField.Suppression, VoiceField.Threshold), pending)
        assertEquals(draft.copy(level = true), rebased)
    }
}
