package com.whalerein.android.corebridge.ports

import com.whalerein.android.state.access.CloudAuthPort
import com.whalerein.android.state.access.DirectoryPort
import com.whalerein.android.state.access.ExternalEntryPort
import com.whalerein.android.state.access.PairingPort
import com.whalerein.android.state.access.ProfilePort
import com.whalerein.android.state.access.StartupPort
import com.whalerein.android.state.attachments.AttachmentAuthorizationPort
import com.whalerein.android.state.attachments.AttachmentCaching
import com.whalerein.android.state.attachments.AttachmentPort
import com.whalerein.android.state.attachments.AttachmentStaging
import com.whalerein.android.state.conversation.DraftPort
import com.whalerein.android.state.conversation.PendingInputPort
import com.whalerein.android.state.conversation.SessionListPort
import com.whalerein.android.state.support.AccountPort
import com.whalerein.android.state.support.CoreFailureSummaryPort
import com.whalerein.android.state.support.OperationsPort

data class AccessPorts(
    val cloudAuth: CloudAuthPort,
    val profiles: ProfilePort,
    val directory: DirectoryPort,
    val pairing: PairingPort,
    val startup: StartupPort,
    val externalEntry: ExternalEntryPort,
)

data class ConversationPorts(
    val pendingInput: PendingInputPort,
    val draft: DraftPort,
    val sessionList: SessionListPort,
)

data class SupportPorts(
    val operations: OperationsPort,
    val account: AccountPort,
    val failureSummary: CoreFailureSummaryPort,
)

data class AttachmentPorts(
    val attachments: AttachmentPort,
    val staging: AttachmentStaging,
    val authorization: AttachmentAuthorizationPort,
    /** Core-owned persistent cache intents for inline images. */
    val caching: AttachmentCaching,
)
