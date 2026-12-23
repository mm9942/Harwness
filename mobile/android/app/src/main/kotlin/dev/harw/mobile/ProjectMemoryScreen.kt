package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobileNewProject
import uniffi.harw_mobile_ffi.MobileProject
import uniffi.harw_mobile_ffi.MobileProjectConfirmation
import uniffi.harw_mobile_ffi.MobileProjectCreateOutcome
import uniffi.harw_mobile_ffi.MobileProjectCreateRefusal
import uniffi.harw_mobile_ffi.MobileProjectFolderDecision
import uniffi.harw_mobile_ffi.MobileProjectMemory
import uniffi.harw_mobile_ffi.MobileProjectMemoryBadge
import uniffi.harw_mobile_ffi.MobileProjectMemoryEdit
import uniffi.harw_mobile_ffi.MobileProjectMemoryOutcome
import uniffi.harw_mobile_ffi.MobileProjectMemorySettings
import uniffi.harw_mobile_ffi.MobileProjectMemorySource
import uniffi.harw_mobile_ffi.MobileProjectMemoryState
import uniffi.harw_mobile_ffi.MobileProjectSourceSelection

// Projects with their own memory: create, settings, release, relink, delete.
// Every change is shown first, sent once after a tap and never repeated.

/** Holds only the kind of a running change, the owner key of its host and the assistant it was for. */
private const val SendingKey = "project.memory.sending"
private const val MaxNameChars = 80
private const val MaxNameBytes = 256

// A project of an assistant is searched in at most this many pages of the project list.
private const val ProjectPages = 10
private const val ProjectPageRows = 200u

/** Starts a new, empty memory after a deletion. The host has no request for it. */
private const val RestartCommand = "harw project new --own-memory"

/** The host refuses a longer selection. */
internal const val ProjectSourceLimit = 16

// ---------------------------------------------------------------------------
// Pure decisions
// ---------------------------------------------------------------------------

internal enum class ProjectMemoryAction { Create, Update, Relink, Delete }

/** The host stays the authority; this only saves a refused request. */
internal fun validProjectName(name: String): Boolean {
    val text = name.trim()
    return text.codePointCount(0, text.length) in 1..MaxNameChars &&
        text.toByteArray().size <= MaxNameBytes &&
        text.any { !it.isWhitespace() && it != '\u200c' && it != '\u200d' } &&
        text.none {
            it.isISOControl() || it == '\u061c' || it in '\u200e'..'\u200f' ||
                it in '\u2028'..'\u202e' || it in '\u2066'..'\u206f'
        }
}

internal data class NewProjectDraft(
    val name: String = "",
    val isolated: Boolean = false,
    val readGeneral: Boolean = false,
    val readProjects: Boolean = false,
    val released: Boolean = false,
) {
    /** Normal memory has no switches. */
    fun choose(isolated: Boolean): NewProjectDraft =
        if (isolated) copy(isolated = true) else NewProjectDraft(name)

    fun request(id: String): MobileNewProject = MobileNewProject(
        requestId = id,
        name = name,
        isolated = isolated,
        readGeneral = isolated && readGeneral,
        readProjects = isolated && readProjects,
        released = isolated && released,
    )
}

/** [settings] is null for a project without its own memory. */
internal data class ProjectMemoryDraft(
    val settings: MobileProjectMemorySettings?,
    val sources: List<MobileProjectSourceSelection>,
) {
    /** Entries of unknown origin belong to the general memory. */
    fun readGeneral(on: Boolean): ProjectMemoryDraft = copy(
        settings = settings?.let {
            it.copy(readGeneral = on, includeUnknownOrigin = on && it.includeUnknownOrigin)
        },
    )

    /** Selecting a project again replaces its old pin. */
    fun select(source: MobileProjectSourceSelection, on: Boolean): ProjectMemoryDraft {
        val others = sources.filterNot { it.projectId == source.projectId }
        return copy(sources = if (on) others + source else others)
    }
}

internal fun projectMemoryDraft(view: MobileProjectMemory): ProjectMemoryDraft =
    ProjectMemoryDraft(view.settings.takeIf { view.state == MobileProjectMemoryState.ISOLATED }, view.selected)

/** Only what the owner changed; null when nothing changed or nothing may change. */
internal fun projectMemoryEdit(view: MobileProjectMemory, draft: ProjectMemoryDraft): MobileProjectMemoryEdit? {
    val old = view.settings
    val new = draft.settings
    val isolated = view.state == MobileProjectMemoryState.ISOLATED
    if (!isolated && view.state != MobileProjectMemoryState.ORDINARY) return null
    if (isolated && (old == null || new == null)) return null
    fun changed(value: (MobileProjectMemorySettings) -> Boolean): Boolean? =
        if (isolated && old != null && new != null && value(old) != value(new)) value(new) else null
    // Without the switch the list is hidden and stays as it is.
    val sources = draft.sources.takeIf {
        (!isolated || new?.readProjects == true) && it.toSet() != view.selected.toSet()
    }
    val edit = MobileProjectMemoryEdit(
        projectKey = view.projectKey,
        projectId = view.projectId,
        expectedRevision = view.revision,
        readGeneral = changed { it.readGeneral },
        includeUnknownOrigin = changed { it.includeUnknownOrigin },
        readProjects = changed { it.readProjects },
        released = changed { it.released },
        sources = sources,
    )
    val empty = edit.readGeneral == null && edit.includeUnknownOrigin == null && edit.readProjects == null &&
        edit.released == null && edit.sources == null
    return edit.takeUnless { empty }
}

/** One line of the list. [listed] is false for a pin the host no longer offers. */
internal data class ProjectSourceRow(
    val selection: MobileProjectSourceSelection,
    val label: String?,
    val selected: Boolean,
    val listed: Boolean,
)

/** Projects with the same name get a number, so that they can be told apart. */
internal fun projectSourceLabels(listed: List<MobileProjectMemorySource>): Map<String, String> {
    val seen = mutableMapOf<String, Int>()
    return listed.associate { source ->
        val number = (seen[source.label] ?: 0) + 1
        seen[source.label] = number
        source.projectId to if (number == 1) source.label else "${source.label} ($number)"
    }
}

/** Pins that are gone or were released anew come first. */
internal fun projectSourceRows(
    listed: List<MobileProjectMemorySource>,
    selected: List<MobileProjectSourceSelection>,
): List<ProjectSourceRow> {
    val labels = projectSourceLabels(listed)
    val offered = listed.map { MobileProjectSourceSelection(it.projectId, it.releaseEpoch) }
    return selected.filterNot { it in offered }.map { ProjectSourceRow(it, labels[it.projectId], true, false) } +
        offered.map { ProjectSourceRow(it, labels[it.projectId], it in selected, true) }
}

/** The whole list is replaced, so every entry must still be offered. */
internal fun projectSourcesReady(
    listed: List<MobileProjectMemorySource>,
    selected: List<MobileProjectSourceSelection>,
): Boolean = selected.size <= ProjectSourceLimit &&
    projectSourceRows(listed, selected).none { !it.listed }

/**
 * Keys of the projects that can be the one with [projectId], the likely ones first. The list describes the
 * host's own assistant, so its state only says that a project has a separated memory. A label proves nothing.
 */
internal fun projectMemoryCandidates(rows: List<MobileProject>, projectId: String, label: String?): List<String> =
    rows.filter { row ->
        val memory = row.memory
        row.projectKey.isNotEmpty() && memory != null && memory.state != MobileProjectMemoryState.ORDINARY &&
            (memory.projectId == null || memory.projectId == projectId)
    }.sortedBy { row ->
        when {
            row.memory?.projectId == projectId -> 0
            row.label == label -> 1
            else -> 2
        }
    }.map { it.projectKey }.distinct()

/** What a change came to, independent of the page that asked. */
internal sealed interface ProjectMemoryAnswer<out T> {
    data class Got<out T>(val value: T) : ProjectMemoryAnswer<T>

    /** The host refused. [session] marks an error that also covers a spent confirmation. */
    data class Refused(val detail: String?, val session: Boolean) : ProjectMemoryAnswer<Nothing>
    data object NotSent : ProjectMemoryAnswer<Nothing>
    data object Unknown : ProjectMemoryAnswer<Nothing>
}

/** [ran] is set directly before the core is called. After that only a refusal proves that nothing changed. */
internal fun <T> projectMemoryAnswer(ran: Boolean, result: Result<T>?): ProjectMemoryAnswer<T> {
    if (!ran) return ProjectMemoryAnswer.NotSent
    if (result == null) return ProjectMemoryAnswer.Unknown
    return result.fold(
        onSuccess = { ProjectMemoryAnswer.Got(it) },
        onFailure = { error ->
            when (error) {
                is MobileException.Session -> ProjectMemoryAnswer.Refused(error.detail, session = true)
                is MobileException.Denied -> ProjectMemoryAnswer.Refused(error.detail, session = false)
                is MobileException.Busy -> ProjectMemoryAnswer.Refused(error.detail, session = false)
                else -> ProjectMemoryAnswer.Unknown
            }
        },
    )
}

/** What a preview shows and what is then sent. */
internal sealed interface ProjectMemoryChange {
    val action: ProjectMemoryAction

    data class Create(val draft: NewProjectDraft) : ProjectMemoryChange {
        override val action get() = ProjectMemoryAction.Create
    }

    data class Update(
        val view: MobileProjectMemory,
        val edit: MobileProjectMemoryEdit,
        val labels: Map<String, String>,
    ) : ProjectMemoryChange {
        override val action get() = ProjectMemoryAction.Update
    }

    data class Relink(
        val view: MobileProjectMemory,
        val projectId: String,
        val decision: MobileProjectFolderDecision,
    ) : ProjectMemoryChange {
        override val action get() = ProjectMemoryAction.Relink
    }

    data class Delete(
        val view: MobileProjectMemory,
        val projectId: String,
        val partId: String,
        val name: String,
        /** Off unless the owner also chose the chats. */
        val deleteChats: Boolean = false,
    ) : ProjectMemoryChange {
        override val action get() = ProjectMemoryAction.Delete
    }
}

internal sealed interface ProjectMemoryPage {
    data object Create : ProjectMemoryPage

    /** [projectId] is set for a project of an assistant. Its [key] is empty until it was found. */
    data class Project(val key: String, val projectId: String? = null, val label: String? = null) : ProjectMemoryPage

    /** The app ended while a change was running. */
    data object Lost : ProjectMemoryPage
}

internal sealed interface ProjectMemoryStage {
    data object Edit : ProjectMemoryStage
    data class Preview(val change: ProjectMemoryChange) : ProjectMemoryStage
    data class Sending(val change: ProjectMemoryChange) : ProjectMemoryStage

    /** The host asks once more. Only a tap spends [confirmation]. */
    data class Confirm(
        val change: ProjectMemoryChange,
        val confirmation: MobileProjectConfirmation,
    ) : ProjectMemoryStage

    data class Created(
        val key: String,
        val label: String,
        val sessionId: String?,
        val projectId: String? = null,
        val isolated: Boolean = false,
    ) : ProjectMemoryStage

    data class Refused(
        val reason: MobileProjectCreateRefusal,
        val existingKey: String?,
        val existingLabel: String?,
    ) : ProjectMemoryStage

    data class Unknown(val action: ProjectMemoryAction) : ProjectMemoryStage
}

internal data class ProjectMemoryNotice(
    @param:StringRes val text: Int,
    val error: Boolean = false,
    val detail: String? = null,
)

/** The next page after an answer. [reread] never sends the change again. */
internal data class ProjectMemoryStep(
    val stage: ProjectMemoryStage,
    val notice: ProjectMemoryNotice? = null,
    val view: MobileProjectMemory? = null,
    val reread: Boolean = false,
)

private fun askAgain(confirming: Boolean): ProjectMemoryNotice? =
    if (confirming) ProjectMemoryNotice(R.string.project_memory_confirm_again) else null

private fun refusedStep(refused: ProjectMemoryAnswer.Refused, confirming: Boolean): ProjectMemoryStep {
    val detail = refused.detail?.takeIf(String::isNotBlank)
    val notice = when {
        confirming && refused.session -> ProjectMemoryNotice(R.string.project_memory_confirm_expired, error = true)
        detail == null -> ProjectMemoryNotice(R.string.project_memory_refused, error = true)
        else -> ProjectMemoryNotice(R.string.project_memory_refused_detail, error = true, detail = detail)
    }
    return ProjectMemoryStep(ProjectMemoryStage.Edit, notice)
}

private val NotSentStep = ProjectMemoryStep(
    ProjectMemoryStage.Edit, ProjectMemoryNotice(R.string.project_memory_not_sent, error = true),
)

internal fun projectCreateStep(
    change: ProjectMemoryChange.Create,
    answer: ProjectMemoryAnswer<MobileProjectCreateOutcome>,
    confirming: Boolean,
): ProjectMemoryStep = when (answer) {
    is ProjectMemoryAnswer.Got -> when (val outcome = answer.value) {
        is MobileProjectCreateOutcome.Created -> ProjectMemoryStep(
            ProjectMemoryStage.Created(
                outcome.memory.projectKey, outcome.memory.label, outcome.sessionId, outcome.memory.projectId,
                isolated = outcome.memory.state == MobileProjectMemoryState.ISOLATED,
            ),
        )
        is MobileProjectCreateOutcome.ConfirmationRequired ->
            ProjectMemoryStep(ProjectMemoryStage.Confirm(change, outcome.confirmation), askAgain(confirming))
        is MobileProjectCreateOutcome.Refused -> ProjectMemoryStep(
            ProjectMemoryStage.Refused(outcome.reason, outcome.existingKey, outcome.existingLabel),
        )
        is MobileProjectCreateOutcome.Unknown -> ProjectMemoryStep(ProjectMemoryStage.Unknown(change.action))
    }
    is ProjectMemoryAnswer.Refused -> refusedStep(answer, confirming)
    ProjectMemoryAnswer.NotSent -> NotSentStep
    ProjectMemoryAnswer.Unknown -> ProjectMemoryStep(ProjectMemoryStage.Unknown(change.action))
}

internal fun projectMemoryStep(
    change: ProjectMemoryChange,
    answer: ProjectMemoryAnswer<MobileProjectMemoryOutcome>,
    confirming: Boolean,
): ProjectMemoryStep = when (answer) {
    is ProjectMemoryAnswer.Got -> when (val outcome = answer.value) {
        is MobileProjectMemoryOutcome.Applied -> ProjectMemoryStep(
            ProjectMemoryStage.Edit, ProjectMemoryNotice(R.string.project_memory_saved), view = outcome.memory,
        )
        is MobileProjectMemoryOutcome.Conflict -> ProjectMemoryStep(
            ProjectMemoryStage.Edit,
            ProjectMemoryNotice(R.string.project_memory_conflict, error = true),
            reread = true,
        )
        is MobileProjectMemoryOutcome.ConfirmationRequired ->
            ProjectMemoryStep(ProjectMemoryStage.Confirm(change, outcome.confirmation), askAgain(confirming))
        is MobileProjectMemoryOutcome.Unavailable -> ProjectMemoryStep(
            ProjectMemoryStage.Edit,
            ProjectMemoryNotice(
                if (change.action == ProjectMemoryAction.Relink) R.string.project_memory_relink_unfit
                else R.string.project_memory_change_unavailable,
                error = true,
            ),
        )
        is MobileProjectMemoryOutcome.Unknown -> ProjectMemoryStep(ProjectMemoryStage.Unknown(change.action))
    }
    is ProjectMemoryAnswer.Refused -> refusedStep(answer, confirming)
    ProjectMemoryAnswer.NotSent -> NotSentStep
    ProjectMemoryAnswer.Unknown -> ProjectMemoryStep(ProjectMemoryStage.Unknown(change.action))
}

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

internal sealed interface ProjectMemoryRead {
    data object Loading : ProjectMemoryRead
    data class Loaded(val view: MobileProjectMemory) : ProjectMemoryRead
    data class Failed(val detail: String?) : ProjectMemoryRead
}

internal sealed interface ProjectSourcesRead {
    data object Loading : ProjectSourcesRead
    data class Loaded(val sources: List<MobileProjectMemorySource>) : ProjectSourcesRead
    data object Failed : ProjectSourcesRead
}

/** Survives a rotation, so that a running change keeps its one answer. */
internal class ProjectMemoryModel(private val savedState: SavedStateHandle) : ViewModel() {
    /** Answer of the host per visit. A failed question stays unknown. */
    private var support by mutableStateOf<Pair<OverviewVisit, Boolean>?>(null)
    var page by mutableStateOf<ProjectMemoryPage?>(null)
        private set
    var stage by mutableStateOf<ProjectMemoryStage>(ProjectMemoryStage.Edit)
        private set
    var notice by mutableStateOf<ProjectMemoryNotice?>(null)
        private set

    /** Why an open page went away by itself. */
    var closed by mutableStateOf<Int?>(null)
        private set
    var draft by mutableStateOf(NewProjectDraft())
        private set
    var loaded by mutableStateOf<ProjectMemoryRead>(ProjectMemoryRead.Loading)
        private set
    var sources by mutableStateOf<ProjectSourcesRead>(ProjectSourcesRead.Loading)
        private set
    var edit by mutableStateOf<ProjectMemoryDraft?>(null)
        private set

    /** The server assistant whose memory the open page shows. Null is the host's own assistant. */
    var instance by mutableStateOf<String?>(null)
        private set

    /** The open page belongs to the host on this phone. */
    var local by mutableStateOf(false)
        private set

    /** Null until the owner wants to delete. */
    var deleteName by mutableStateOf<String?>(null)
        private set

    /** Off until the owner also chooses the chats. Belongs to [deleteName]. */
    var deleteChats by mutableStateOf(false)
        private set

    /** The connection the open page may use; null while there is none. */
    private var visit by mutableStateOf<OverviewVisit?>(null)
    private var owner by mutableStateOf<String?>(null)
    private var reading: Job? = null
    private var starting = false

    val busy: Boolean get() = stage is ProjectMemoryStage.Sending
    val connected: Boolean get() = visit != null

    init {
        val saved = savedState.get<ArrayList<String>>(SendingKey)
        val action = ProjectMemoryAction.entries.firstOrNull { it.name == saved?.firstOrNull() }
        if (action != null) {
            owner = saved?.getOrNull(1)
            instance = saved?.getOrNull(2)
            page = ProjectMemoryPage.Lost
            stage = ProjectMemoryStage.Unknown(action)
        }
    }

    fun supported(visit: OverviewVisit?): Boolean = visit != null && support == (visit to true)

    /** Whether [now] is the host the open page belongs to. */
    fun onHost(now: OverviewVisit?): Boolean = now != null && now.owner == owner

    suspend fun probe(connection: HarwConnection, visit: OverviewVisit?) {
        if (visit == null || support?.first == visit) return
        connection.overviewCall(visit) { core, _ -> core.projectMemorySupported() }
            .onSuccess { support = visit to it }
    }

    /** Keeps the open page in step with the connection. A running change is left alone. */
    suspend fun follow(connection: HarwConnection, now: OverviewVisit?) {
        probe(connection, now)
        val open = page ?: return
        if (busy || open == ProjectMemoryPage.Lost || now == visit) return
        // A shown result stays, also when its connection is gone.
        val result = stage is ProjectMemoryStage.Created || stage is ProjectMemoryStage.Refused ||
            stage is ProjectMemoryStage.Unknown
        if (now != null && !onHost(now)) {
            visit = null
            if (!result) closeWith(R.string.project_memory_closed_connection)
            return
        }
        visit = now
        if (result) return
        if (now != null && support == (now to false)) {
            closeWith(R.string.project_memory_closed_unsupported)
            return
        }
        dropConfirmation()
        if (stage is ProjectMemoryStage.Preview || stage is ProjectMemoryStage.Confirm) {
            stage = ProjectMemoryStage.Edit
        }
        if (notice == null) {
            notice = ProjectMemoryNotice(R.string.project_memory_connection_changed, error = true)
        }
        if (open is ProjectMemoryPage.Project && now != null && loaded !is ProjectMemoryRead.Loaded) reload(connection)
    }

    /** [legacy] is the old dialog, for a host that does not offer this. */
    fun startCreate(
        connection: HarwConnection, visit: OverviewVisit?, instance: String? = null, legacy: () -> Unit,
    ) {
        if (page != null || starting) return
        if (visit != null && support?.first != visit) {
            starting = true
            viewModelScope.launch {
                try {
                    probe(connection, visit)
                } finally {
                    starting = false
                }
                if (supported(visit)) open(ProjectMemoryPage.Create, visit, instance) else legacy()
            }
        } else if (visit != null && supported(visit)) {
            open(ProjectMemoryPage.Create, visit, instance)
        } else {
            legacy()
        }
    }

    fun openProject(connection: HarwConnection, visit: OverviewVisit?, projectKey: String, instance: String? = null) {
        if (page != null || visit == null || projectKey.isEmpty() || !supported(visit)) return
        open(ProjectMemoryPage.Project(projectKey), visit, instance)
        reload(connection)
    }

    /** The list of an assistant names no key, so the page looks for it first. */
    fun openAssistantProject(
        connection: HarwConnection, visit: OverviewVisit?, instance: String, projectId: String, label: String?,
    ) {
        if (page != null || visit == null || projectId.isEmpty() || !supported(visit)) return
        open(ProjectMemoryPage.Project("", projectId, label?.takeIf(String::isNotBlank)), visit, instance)
        reload(connection)
    }

    private fun open(target: ProjectMemoryPage, on: OverviewVisit, assistant: String?) {
        if (page != null) return
        reset()
        page = target
        visit = on
        owner = on.owner
        local = on.local
        instance = assistant
    }

    fun back() {
        when {
            busy -> Unit
            stage is ProjectMemoryStage.Preview || stage is ProjectMemoryStage.Confirm -> {
                dropConfirmation()
                notice = null
                stage = ProjectMemoryStage.Edit
            }
            else -> close()
        }
    }

    fun close() {
        if (!busy) reset()
    }

    private fun closeWith(@StringRes why: Int) {
        // Keep the text of a change that was just answered.
        val last = notice
        reset()
        notice = last
        closed = why
    }

    private fun reset() {
        dropConfirmation()
        reading?.cancel()
        reading = null
        savedState.remove<ArrayList<String>>(SendingKey)
        page = null
        stage = ProjectMemoryStage.Edit
        notice = null
        closed = null
        draft = NewProjectDraft()
        loaded = ProjectMemoryRead.Loading
        sources = ProjectSourcesRead.Loading
        edit = null
        deleteName = null
        deleteChats = false
        visit = null
        owner = null
        local = false
        instance = null
    }

    private fun dropConfirmation() {
        (stage as? ProjectMemoryStage.Confirm)?.confirmation?.destroy()
    }

    fun write(next: NewProjectDraft) {
        if (stage == ProjectMemoryStage.Edit) draft = next
    }

    fun write(next: ProjectMemoryDraft) {
        if (stage == ProjectMemoryStage.Edit) edit = next
    }

    fun writeDeleteName(name: String?) {
        if (stage != ProjectMemoryStage.Edit) return
        deleteName = name
        if (name == null) deleteChats = false
    }

    fun writeDeleteChats(on: Boolean) {
        if (stage == ProjectMemoryStage.Edit && deleteName != null) deleteChats = on
    }

    fun readAgain(connection: HarwConnection) {
        if (busy) return
        notice = null
        reload(connection)
    }

    private fun reload(connection: HarwConnection) {
        val on = visit ?: return
        val target = page as? ProjectMemoryPage.Project ?: return
        val assistant = instance
        dropConfirmation()
        stage = ProjectMemoryStage.Edit
        loaded = ProjectMemoryRead.Loading
        edit = null
        deleteName = null
        deleteChats = false
        reading?.cancel()
        reading = viewModelScope.launch {
            connection.overviewCall(on) { core, link -> core.readProjectMemory(target, link, assistant) }
                .onSuccess { view ->
                    if (view == null) {
                        loaded = ProjectMemoryRead.Failed(null)
                        return@onSuccess
                    }
                    if (target.key != view.projectKey && page == target) page = target.copy(key = view.projectKey)
                    show(view)
                    readSources(connection, on, view)
                }
                .onFailure { loaded = ProjectMemoryRead.Failed(it.message) }
        }
    }

    private fun show(view: MobileProjectMemory) {
        loaded = ProjectMemoryRead.Loaded(view)
        edit = projectMemoryDraft(view)
        deleteName = null
        deleteChats = false
    }

    private suspend fun readSources(connection: HarwConnection, on: OverviewVisit, view: MobileProjectMemory) {
        if (view.state != MobileProjectMemoryState.ORDINARY && view.state != MobileProjectMemoryState.ISOLATED) return
        sources = ProjectSourcesRead.Loading
        val assistant = instance
        sources = connection.overviewCall(on) { core, link ->
            core.projectMemorySourcesOnLink(view.projectKey, link, assistant)
        }.fold({ ProjectSourcesRead.Loaded(it) }, { ProjectSourcesRead.Failed })
    }

    /** The change the shown settings page would send; null = nothing to send, or not possible yet. */
    fun pendingUpdate(): ProjectMemoryChange.Update? {
        val view = (loaded as? ProjectMemoryRead.Loaded)?.view ?: return null
        val change = projectMemoryEdit(view, edit ?: return null) ?: return null
        val listed = (sources as? ProjectSourcesRead.Loaded)?.sources
        val wanted = change.sources
        if (wanted != null && (listed == null || !projectSourcesReady(listed, wanted))) return null
        return ProjectMemoryChange.Update(view, change, projectSourceLabels(listed.orEmpty()))
    }

    fun reviewCreate() {
        if (page == ProjectMemoryPage.Create && validProjectName(draft.name)) {
            review(ProjectMemoryChange.Create(draft.copy(name = draft.name.trim())))
        }
    }

    fun reviewUpdate() {
        pendingUpdate()?.let(::review)
    }

    fun reviewRelink(decision: MobileProjectFolderDecision) {
        val view = (loaded as? ProjectMemoryRead.Loaded)?.view ?: return
        val id = view.projectId ?: return
        if (view.state == MobileProjectMemoryState.LOCKED) review(ProjectMemoryChange.Relink(view, id, decision))
    }

    fun reviewDelete() {
        val view = (loaded as? ProjectMemoryRead.Loaded)?.view ?: return
        val id = view.projectId ?: return
        val part = view.partId ?: return
        if (view.state == MobileProjectMemoryState.ISOLATED && deleteName == view.label) {
            review(ProjectMemoryChange.Delete(view, id, part, view.label, deleteChats))
        }
    }

    private fun review(change: ProjectMemoryChange) {
        if (stage != ProjectMemoryStage.Edit || visit == null) return
        notice = null
        stage = ProjectMemoryStage.Preview(change)
    }

    /** Only from a tap on the shown preview. */
    fun send(connection: HarwConnection) {
        val shown = stage as? ProjectMemoryStage.Preview ?: return
        submit(connection, shown.change, null)
    }

    /** Only from a second tap on the shown effect. */
    fun confirm(connection: HarwConnection) {
        val shown = stage as? ProjectMemoryStage.Confirm ?: return
        submit(connection, shown.change, shown.confirmation)
    }

    private fun submit(
        connection: HarwConnection,
        change: ProjectMemoryChange,
        confirmation: MobileProjectConfirmation?,
    ) {
        val on = visit ?: return
        val assistant = instance
        val confirming = confirmation != null
        notice = null
        stage = ProjectMemoryStage.Sending(change)
        savedState[SendingKey] = arrayListOf(change.action.name, on.owner).apply { if (assistant != null) add(assistant) }
        val requestId = connection.overviewMsgId()
        viewModelScope.launch {
            if (change is ProjectMemoryChange.Create) {
                val answer = ask(connection, on) { core, link ->
                    if (confirmation != null) core.projectCreateConfirm(confirmation, link)
                    else core.projectCreateOnLink(change.draft.request(requestId), link, assistant)
                }
                answered(confirmation)
                val step = projectCreateStep(change, answer, confirming)
                val made = step.stage as? ProjectMemoryStage.Created
                if (made != null) created(connection, on, made) else take(connection, step)
            } else {
                val answer = ask(connection, on) { core, link ->
                    if (confirmation != null) core.projectMemoryConfirm(confirmation, link)
                    else core.sendProjectChange(change, link, assistant)
                }
                answered(confirmation)
                val step = projectMemoryStep(change, answer, confirming)
                val moved = step.view?.projectKey
                if (assistant != null && change is ProjectMemoryChange.Relink && moved != null) {
                    relinked(connection, step, moved)
                } else {
                    take(connection, step)
                }
            }
        }
    }

    private fun answered(confirmation: MobileProjectConfirmation?) {
        savedState.remove<ArrayList<String>>(SendingKey)
        confirmation?.destroy()
    }

    /** `overviewCall` drops the answer when the connection changed meanwhile, so it is kept here. */
    private suspend fun <T> ask(
        connection: HarwConnection,
        on: OverviewVisit,
        call: (MobileCore, String) -> T,
    ): ProjectMemoryAnswer<T> {
        var ran = false
        var kept: Result<T>? = null
        connection.overviewCall(on) { core, link ->
            ran = true
            runCatching { call(core, link) }.also { kept = it }.getOrThrow()
        }
        return projectMemoryAnswer(ran, kept)
    }

    /** The answer describes the host's own assistant and can name a new key. The page reads its assistant again. */
    private fun relinked(connection: HarwConnection, step: ProjectMemoryStep, key: String) {
        notice = step.notice
        stage = step.stage
        page = (page as? ProjectMemoryPage.Project)?.copy(key = key) ?: page
        connection.refreshProjects()
        reload(connection)
    }

    /** The first chat, created once with the key the host returned. An assistant talks in its own conversation. */
    private suspend fun created(connection: HarwConnection, on: OverviewVisit, made: ProjectMemoryStage.Created) {
        val session = if (instance != null) null else made.sessionId ?: (
            ask(connection, on) { core, link -> core.createInProjectOnLink(made.key, null, link) }
                as? ProjectMemoryAnswer.Got
            )?.value?.sessionId
        draft = NewProjectDraft()
        stage = made.copy(sessionId = session)
        connection.refreshProjects()
        connection.refreshSessions()
    }

    private fun take(connection: HarwConnection, step: ProjectMemoryStep) {
        notice = step.notice
        stage = step.stage
        if (step.stage == ProjectMemoryStage.Unknown(ProjectMemoryAction.Create)) draft = NewProjectDraft()
        val view = step.view
        if (view != null) {
            show(view)
            connection.refreshProjects()
            val on = visit
            reading?.cancel()
            reading = if (on == null) null else viewModelScope.launch { readSources(connection, on, view) }
        }
        if (step.reread) reload(connection)
    }
}

/** Null when the project of the assistant was not found. */
private fun MobileCore.readProjectMemory(
    target: ProjectMemoryPage.Project, link: String, assistant: String?,
): MobileProjectMemory? {
    val projectId = target.projectId ?: return projectMemoryOnLink(target.key, link, assistant)
    // A refused candidate says nothing about the others.
    fun read(key: String): MobileProjectMemory? = try {
        projectMemoryOnLink(key, link, assistant).takeIf { it.projectId == projectId }
    } catch (_: MobileException.Denied) {
        null
    } catch (_: MobileException.Session) {
        null
    }
    if (target.key.isNotEmpty()) read(target.key)?.let { return it }
    val rows = mutableListOf<MobileProject>()
    var cursor: String? = null
    for (page in 0 until ProjectPages) {
        val found = listProjects(null, cursor, ProjectPageRows)
        rows += found.projects
        cursor = found.nextCursor ?: break
    }
    return projectMemoryCandidates(rows, projectId, target.label).firstNotNullOfOrNull(::read)
}

/** A creation never comes here; it has its own outcome. A relink covers the memories of all assistants. */
private fun MobileCore.sendProjectChange(
    change: ProjectMemoryChange, link: String, assistant: String?,
): MobileProjectMemoryOutcome =
    when (change) {
        is ProjectMemoryChange.Create -> error("not a memory change")
        is ProjectMemoryChange.Update -> projectMemoryUpdateOnLink(change.edit, link, assistant)
        is ProjectMemoryChange.Relink -> projectMemoryRelinkOnLink(
            change.view.projectKey, change.projectId, change.view.revision, change.decision, link,
        )
        is ProjectMemoryChange.Delete -> projectMemoryDeleteOnLink(
            change.view.projectKey, change.projectId, change.partId, change.view.revision, change.name, link, assistant,
            change.deleteChats,
        )
    }

// ---------------------------------------------------------------------------
// Texts
// ---------------------------------------------------------------------------

/** Null when the host makes no statement and for normal memory. */
@Composable
internal fun projectMemoryBadgeText(badge: MobileProjectMemoryBadge?): String? = when (badge?.state) {
    null, MobileProjectMemoryState.ORDINARY -> null
    MobileProjectMemoryState.ISOLATED -> stringResource(
        if (badge?.settings?.released == true) R.string.project_memory_badge_released
        else R.string.project_memory_isolated,
    )
    MobileProjectMemoryState.LOCKED -> stringResource(R.string.project_memory_badge_locked)
    MobileProjectMemoryState.DELETING -> stringResource(R.string.project_memory_badge_deleting)
    MobileProjectMemoryState.DELETED -> stringResource(R.string.project_memory_badge_deleted)
    MobileProjectMemoryState.UNAVAILABLE -> stringResource(R.string.project_memory_badge_unavailable)
    MobileProjectMemoryState.UNKNOWN -> stringResource(R.string.project_memory_badge_unknown)
}

/** What the header of a chat says about the memory. Empty without a statement and for normal memory. */
internal fun projectMemoryHeaderParts(badge: MobileProjectMemoryBadge?): List<Int> = when (badge?.state) {
    null, MobileProjectMemoryState.ORDINARY -> emptyList()
    MobileProjectMemoryState.ISOLATED -> listOf(R.string.project_memory_isolated, readsText(badge?.settings))
    MobileProjectMemoryState.LOCKED -> listOf(R.string.project_memory_badge_locked)
    MobileProjectMemoryState.DELETING -> listOf(R.string.project_memory_badge_deleting)
    MobileProjectMemoryState.DELETED -> listOf(R.string.project_memory_badge_deleted)
    MobileProjectMemoryState.UNAVAILABLE -> listOf(R.string.project_memory_badge_unavailable)
    MobileProjectMemoryState.UNKNOWN -> listOf(R.string.project_memory_badge_unknown)
}

/** The project that knowledge learned in this chat goes to, when the host names another one. */
internal fun projectMemoryLearnedIn(badge: MobileProjectMemoryBadge?): String? =
    badge?.learnedIn?.takeIf(String::isNotBlank)

/** Missing settings are not the same as no rights. */
@StringRes
private fun readsText(settings: MobileProjectMemorySettings?): Int = when {
    settings == null -> R.string.project_memory_reads_unknown
    settings.readGeneral && settings.readProjects -> R.string.project_memory_reads_both
    settings.readGeneral -> R.string.project_memory_reads_general
    settings.readProjects -> R.string.project_memory_reads_projects
    else -> R.string.project_memory_reads_own
}

@StringRes
private fun deleteText(chats: Boolean): Int =
    if (chats) R.string.project_memory_delete_text_chats else R.string.project_memory_delete_text

@StringRes
private fun createRefusalText(reason: MobileProjectCreateRefusal): Int = when (reason) {
    MobileProjectCreateRefusal.KNOWN_PROJECT -> R.string.project_memory_refusal_project
    MobileProjectCreateRefusal.KNOWN_REPOSITORY -> R.string.project_memory_refusal_repository
    MobileProjectCreateRefusal.KNOWN_SUBFOLDER -> R.string.project_memory_refusal_subfolder
    MobileProjectCreateRefusal.KNOWN_PARENT -> R.string.project_memory_refusal_parent
    MobileProjectCreateRefusal.SCAN_LIMIT -> R.string.project_memory_refusal_scan
    MobileProjectCreateRefusal.PROJECT_LIMIT -> R.string.project_memory_refusal_limit
    MobileProjectCreateRefusal.REQUEST_MISMATCH -> R.string.project_memory_refusal_request
    MobileProjectCreateRefusal.UNAVAILABLE -> R.string.project_memory_refusal_unavailable
    MobileProjectCreateRefusal.UNKNOWN -> R.string.project_memory_refusal_unknown
}

@StringRes
private fun decisionTitle(decision: MobileProjectFolderDecision): Int = when (decision) {
    MobileProjectFolderDecision.MOVED -> R.string.project_memory_moved
    MobileProjectFolderDecision.PART_OF -> R.string.project_memory_part_of
    MobileProjectFolderDecision.SEPARATE -> R.string.project_memory_separate
}

@StringRes
private fun decisionText(decision: MobileProjectFolderDecision): Int = when (decision) {
    MobileProjectFolderDecision.MOVED -> R.string.project_memory_moved_text
    MobileProjectFolderDecision.PART_OF -> R.string.project_memory_part_of_text
    MobileProjectFolderDecision.SEPARATE -> R.string.project_memory_separate_text
}

@Composable
private fun onOff(on: Boolean): String =
    stringResource(if (on) R.string.project_memory_on else R.string.project_memory_off)

// ---------------------------------------------------------------------------
// Screen
// ---------------------------------------------------------------------------

/**
 * Placed once per window. [onOpenChat] returns false when the window cannot show the chat now, and so does
 * [onOpenAssistantProject] for the conversation of a project ID.
 */
@Composable
internal fun ProjectMemoryHost(
    model: ProjectMemoryModel,
    connection: HarwConnection,
    visit: OverviewVisit?,
    onOpenChat: (String, String) -> Boolean,
    onOpenProject: (String) -> Unit,
    onOpenAssistantProject: ((String) -> Boolean)? = null,
) {
    val openChat by rememberUpdatedState(onOpenChat)
    val openAssistant by rememberUpdatedState(onOpenAssistantProject)
    LaunchedEffect(model, connection, visit, model.busy) { model.follow(connection, visit) }
    model.closed?.let { why ->
        AlertDialog(
            onDismissRequest = model::close,
            title = { Text(stringResource(R.string.project_memory_title)) },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    model.notice?.let { NoticeLine(it) }
                    Text(stringResource(why))
                }
            },
            confirmButton = { TextButton(onClick = model::close) { Text(stringResource(R.string.project_memory_close)) } },
        )
    }
    val page = model.page ?: return
    val onHost = model.onHost(visit)
    val created = model.stage as? ProjectMemoryStage.Created
    LaunchedEffect(created, onHost) {
        val made = created ?: return@LaunchedEffect
        if (model.instance != null) {
            val project = made.projectId?.takeIf { made.isolated } ?: return@LaunchedEffect
            if (onHost && openAssistant?.invoke(project) == true) model.close()
            return@LaunchedEffect
        }
        val session = made.sessionId ?: return@LaunchedEffect
        if (onHost && openChat(made.key, session)) model.close()
    }
    val openProject: (String) -> Unit = { key ->
        model.close()
        onOpenProject(key)
    }
    Dialog(
        onDismissRequest = model::back,
        properties = DialogProperties(usePlatformDefaultWidth = false, dismissOnClickOutside = false),
    ) {
        Surface(Modifier.fillMaxSize()) {
            Column(Modifier.fillMaxSize()) {
                HarwHeader(title = pageTitle(model, page), onBack = model::back) {}
                LazyColumn(
                    contentPadding = PaddingValues(12.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    model.notice?.let { notice -> item { NoticeLine(notice) } }
                    when (val stage = model.stage) {
                        ProjectMemoryStage.Edit -> when (page) {
                            ProjectMemoryPage.Create -> createForm(model)
                            is ProjectMemoryPage.Project -> projectSettings(model, connection)
                            ProjectMemoryPage.Lost -> Unit
                        }
                        is ProjectMemoryStage.Preview -> {
                            changeEffect(stage.change, model.instance != null)
                            item {
                                Actions {
                                    Button(onClick = { model.send(connection) }, enabled = model.connected) {
                                        Text(stringResource(sendLabel(stage.change)))
                                    }
                                    OutlinedButton(onClick = model::back) {
                                        Text(stringResource(R.string.project_memory_back))
                                    }
                                }
                            }
                        }
                        is ProjectMemoryStage.Sending -> {
                            item { LinearProgressIndicator(Modifier.fillMaxWidth()) }
                            item { StatusMessage(stringResource(R.string.project_memory_sending)) }
                            changeEffect(stage.change, model.instance != null)
                        }
                        is ProjectMemoryStage.Confirm -> {
                            item { Heading(R.string.project_memory_confirm_title) }
                            item { StatusMessage(stringResource(R.string.project_memory_confirm_text)) }
                            changeEffect(stage.change, model.instance != null)
                            item {
                                Actions {
                                    Button(onClick = { model.confirm(connection) }, enabled = model.connected) {
                                        Text(stringResource(R.string.project_memory_confirm))
                                    }
                                    OutlinedButton(onClick = model::back) {
                                        Text(stringResource(R.string.directory_cancel))
                                    }
                                }
                            }
                        }
                        is ProjectMemoryStage.Created -> if (model.instance != null) {
                            assistantProjectCreated(stage, onHost, model, openAssistant)
                        } else createdResult(stage, onHost, model, openChat, openProject)
                        is ProjectMemoryStage.Refused -> refusedResult(stage, onHost, model, openProject)
                        is ProjectMemoryStage.Unknown -> unknownResult(stage.action, page, onHost, model, connection)
                    }
                }
            }
        }
    }
}

@Composable
private fun pageTitle(model: ProjectMemoryModel, page: ProjectMemoryPage): String = when (page) {
    ProjectMemoryPage.Create -> stringResource(R.string.directory_new_project)
    is ProjectMemoryPage.Project -> (model.loaded as? ProjectMemoryRead.Loaded)
        ?.let { stringResource(R.string.project_memory_title_of, it.view.label) }
        ?: page.label?.let { stringResource(R.string.project_memory_title_of, it) }
        ?: stringResource(R.string.project_memory_title)
    ProjectMemoryPage.Lost -> stringResource(R.string.project_memory_title)
}

@StringRes
private fun sendLabel(change: ProjectMemoryChange): Int = when (change) {
    is ProjectMemoryChange.Create -> R.string.directory_create
    is ProjectMemoryChange.Update -> R.string.project_memory_save
    is ProjectMemoryChange.Relink -> R.string.project_memory_save
    is ProjectMemoryChange.Delete -> R.string.project_memory_delete
}

private fun LazyListScope.createForm(model: ProjectMemoryModel) {
    val draft = model.draft
    item {
        OutlinedTextField(
            value = draft.name,
            onValueChange = { model.write(draft.copy(name = it)) },
            modifier = Modifier.fillMaxWidth(),
            singleLine = true,
            isError = draft.name.isNotBlank() && !validProjectName(draft.name),
            label = { Text(stringResource(R.string.directory_project_name)) },
            supportingText = { Text(stringResource(R.string.project_memory_name_rule)) },
        )
    }
    item { Heading(R.string.project_memory_choice) }
    item {
        ChoiceLine(R.string.project_memory_normal, R.string.project_memory_normal_text, !draft.isolated) {
            model.write(draft.choose(isolated = false))
        }
    }
    item {
        ChoiceLine(R.string.project_memory_isolated, R.string.project_memory_isolated_text, draft.isolated) {
            model.write(draft.choose(isolated = true))
        }
    }
    item { Note(R.string.project_memory_choice_final) }
    if (draft.isolated) {
        item {
            SwitchLine(stringResource(R.string.project_memory_read_general), draft.readGeneral) {
                model.write(draft.copy(readGeneral = it))
            }
        }
        if (model.instance != null && draft.readGeneral) item { Note(R.string.uia_projects_general_recall) }
        item {
            SwitchLine(stringResource(R.string.project_memory_read_projects), draft.readProjects) {
                model.write(draft.copy(readProjects = it))
            }
        }
        item {
            SwitchLine(stringResource(R.string.project_memory_released), draft.released) {
                model.write(draft.copy(released = it))
            }
        }
    }
    item {
        Actions {
            Button(onClick = model::reviewCreate, enabled = model.connected && validProjectName(draft.name)) {
                Text(stringResource(R.string.project_memory_review))
            }
            TextButton(onClick = model::close) { Text(stringResource(R.string.directory_cancel)) }
        }
    }
}

private fun LazyListScope.projectSettings(model: ProjectMemoryModel, connection: HarwConnection) {
    when (val read = model.loaded) {
        ProjectMemoryRead.Loading -> item { StatusMessage(stringResource(R.string.project_memory_loading)) }
        is ProjectMemoryRead.Failed -> {
            item {
                StatusMessage(
                    read.detail?.takeIf(String::isNotBlank)
                        ?.let { stringResource(R.string.project_memory_load_failed_detail, it) }
                        ?: stringResource(R.string.project_memory_load_failed),
                    error = true,
                )
            }
            readAgain(model, connection)
        }
        is ProjectMemoryRead.Loaded -> {
            val view = read.view
            val edit = model.edit
            when (view.state) {
                MobileProjectMemoryState.ORDINARY -> {
                    item { StatusMessage(stringResource(R.string.project_memory_ordinary_text)) }
                    if (edit != null) {
                        sourceList(model, connection, edit)
                        saveButton(model)
                    }
                }
                MobileProjectMemoryState.ISOLATED -> {
                    val settings = edit?.settings
                    if (edit == null || settings == null) {
                        item { StatusMessage(stringResource(R.string.project_memory_unknown_text), error = true) }
                        readAgain(model, connection)
                    } else {
                        isolatedSettings(model, connection, view, edit, settings)
                    }
                }
                MobileProjectMemoryState.LOCKED -> lockedChoices(model, view)
                MobileProjectMemoryState.DELETING -> stateOnly(model, connection, R.string.project_memory_deleting_text)
                MobileProjectMemoryState.DELETED -> {
                    item { StatusMessage(stringResource(R.string.project_memory_deleted_text)) }
                    item { RestartNote(assistant = model.instance != null, local = model.local) }
                    readAgain(model, connection)
                }
                MobileProjectMemoryState.UNAVAILABLE ->
                    stateOnly(model, connection, R.string.project_memory_unavailable_text)
                MobileProjectMemoryState.UNKNOWN -> stateOnly(model, connection, R.string.project_memory_unknown_text)
            }
        }
    }
}

private fun LazyListScope.stateOnly(model: ProjectMemoryModel, connection: HarwConnection, @StringRes text: Int) {
    item { StatusMessage(stringResource(text)) }
    readAgain(model, connection)
}

/** Only names the way to a new, empty memory; this page has no request for it. */
@Composable
private fun RestartNote(assistant: Boolean, local: Boolean) = Note(
    when {
        assistant -> stringResource(
            R.string.project_memory_restart_assistant, stringResource(R.string.uia_projects_start_empty),
        )
        local -> stringResource(R.string.project_memory_restart_phone)
        else -> stringResource(R.string.project_memory_restart, RestartCommand)
    },
)

private fun LazyListScope.readAgain(model: ProjectMemoryModel, connection: HarwConnection) {
    item {
        OutlinedButton(onClick = { model.readAgain(connection) }, enabled = model.connected) {
            Text(stringResource(R.string.project_memory_read_again))
        }
    }
}

private fun LazyListScope.isolatedSettings(
    model: ProjectMemoryModel,
    connection: HarwConnection,
    view: MobileProjectMemory,
    edit: ProjectMemoryDraft,
    settings: MobileProjectMemorySettings,
) {
    val assistant = model.instance != null
    if (assistant) item { Note(R.string.uia_projects_scope) }
    item { StatusMessage(stringResource(R.string.project_memory_isolated_text)) }
    item {
        SwitchLine(stringResource(R.string.project_memory_read_general), settings.readGeneral) {
            model.write(edit.readGeneral(it))
        }
    }
    if (assistant) item { Note(R.string.uia_projects_general_recall) }
    if (settings.readGeneral) {
        item {
            val count = view.unknownOriginEntries
            SwitchLine(
                stringResource(R.string.project_memory_unknown_origin),
                settings.includeUnknownOrigin,
                // Not counted is not zero.
                if (count == null) stringResource(R.string.project_memory_unknown_origin_uncounted)
                else stringResource(R.string.project_memory_unknown_origin_count, count.toString()),
            ) { model.write(edit.copy(settings = settings.copy(includeUnknownOrigin = it))) }
        }
    }
    item {
        SwitchLine(stringResource(R.string.project_memory_read_projects), settings.readProjects) {
            model.write(edit.copy(settings = settings.copy(readProjects = it)))
        }
    }
    if (settings.readProjects) sourceList(model, connection, edit)
    if (assistant) item { Note(R.string.uia_projects_switch_off) }
    item {
        SwitchLine(
            stringResource(R.string.project_memory_released), settings.released,
            stringResource(R.string.project_memory_released_text),
        ) { model.write(edit.copy(settings = settings.copy(released = it))) }
    }
    saveButton(model)
    item { Heading(R.string.project_memory_delete_title) }
    item { Note(deleteText(model.deleteChats)) }
    if (assistant && !model.deleteChats) item { Note(R.string.uia_projects_delete_chat) }
    val typed = model.deleteName
    if (typed == null) {
        item {
            OutlinedButton(onClick = { model.writeDeleteName("") }) {
                Text(stringResource(R.string.project_memory_delete))
            }
        }
    } else {
        item {
            OutlinedTextField(
                value = typed,
                onValueChange = { model.writeDeleteName(it) },
                modifier = Modifier.fillMaxWidth(),
                singleLine = true,
                label = { Text(stringResource(R.string.directory_project_name)) },
                supportingText = { Text(stringResource(R.string.project_memory_delete_name, view.label)) },
            )
        }
        item {
            SwitchLine(
                stringResource(R.string.project_memory_delete_chats), model.deleteChats,
                stringResource(R.string.project_memory_delete_chats_final),
            ) { model.writeDeleteChats(it) }
        }
        item {
            Actions {
                Button(onClick = model::reviewDelete, enabled = model.connected && typed == view.label) {
                    Text(stringResource(R.string.project_memory_review))
                }
                TextButton(onClick = { model.writeDeleteName(null) }) {
                    Text(stringResource(R.string.directory_cancel))
                }
            }
        }
    }
}

private fun LazyListScope.saveButton(model: ProjectMemoryModel) {
    item {
        Button(onClick = model::reviewUpdate, enabled = model.connected && model.pendingUpdate() != null) {
            Text(stringResource(R.string.project_memory_review))
        }
    }
}

private fun LazyListScope.sourceList(
    model: ProjectMemoryModel,
    connection: HarwConnection,
    edit: ProjectMemoryDraft,
) {
    item { Heading(R.string.project_memory_sources) }
    when (val read = model.sources) {
        ProjectSourcesRead.Loading -> item { StatusMessage(stringResource(R.string.project_memory_sources_loading)) }
        ProjectSourcesRead.Failed -> {
            item { StatusMessage(stringResource(R.string.project_memory_sources_failed), error = true) }
            readAgain(model, connection)
        }
        is ProjectSourcesRead.Loaded -> {
            val rows = projectSourceRows(read.sources, edit.sources)
            if (rows.isEmpty()) item { StatusMessage(stringResource(R.string.project_memory_sources_empty)) }
            if (rows.any { !it.listed }) {
                item { StatusMessage(stringResource(R.string.project_memory_sources_stale), error = true) }
            }
            items(rows, key = { "source:${it.selection.projectId}:${it.selection.releaseEpoch}" }) { row ->
                val known = edit.sources.any { it.projectId == row.selection.projectId }
                SourceLine(row, enabled = row.selected || known || edit.sources.size < ProjectSourceLimit) {
                    model.write(edit.select(row.selection, it))
                }
            }
            if (edit.sources.size >= ProjectSourceLimit) {
                item { Note(stringResource(R.string.project_memory_sources_limit, ProjectSourceLimit)) }
            }
        }
    }
}

private fun LazyListScope.lockedChoices(model: ProjectMemoryModel, view: MobileProjectMemory) {
    item { StatusMessage(stringResource(R.string.project_memory_locked_text), error = true) }
    if (model.instance != null) item { Note(R.string.uia_projects_relink_all) }
    if (view.projectId == null) return
    for (decision in MobileProjectFolderDecision.entries) {
        item {
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Note(decisionText(decision))
                OutlinedButton(onClick = { model.reviewRelink(decision) }, enabled = model.connected) {
                    Text(stringResource(decisionTitle(decision)))
                }
            }
        }
    }
}

/** The same lines before sending, while sending and at the host's confirmation. [assistant] is a server assistant. */
private fun LazyListScope.changeEffect(change: ProjectMemoryChange, assistant: Boolean) {
    when (change) {
        is ProjectMemoryChange.Create -> {
            val draft = change.draft
            item { ValueLine(R.string.directory_project_name, draft.name) }
            item {
                ValueLine(
                    R.string.project_memory_choice,
                    stringResource(
                        if (draft.isolated) R.string.project_memory_isolated else R.string.project_memory_normal,
                    ),
                )
            }
            if (draft.isolated) {
                item { ValueLine(R.string.project_memory_read_general, onOff(draft.readGeneral)) }
                item { ValueLine(R.string.project_memory_read_projects, onOff(draft.readProjects)) }
                item { ValueLine(R.string.project_memory_released, onOff(draft.released)) }
            }
            item {
                Note(if (draft.isolated) R.string.project_memory_isolated_text else R.string.project_memory_normal_text)
            }
            item { Note(R.string.project_memory_choice_final) }
            if (assistant && draft.isolated && draft.readGeneral) item { Note(R.string.uia_projects_general_recall) }
            if (draft.released) item { Note(R.string.project_memory_release_effect) }
            if (draft.isolated) item { Note(R.string.project_memory_update_services) }
        }
        is ProjectMemoryChange.Update -> updateEffect(change, assistant)
        is ProjectMemoryChange.Relink -> {
            item { ValueLine(R.string.directory_project, change.view.label) }
            item { Heading(decisionTitle(change.decision)) }
            item { Note(decisionText(change.decision)) }
        }
        is ProjectMemoryChange.Delete -> {
            item { ValueLine(R.string.directory_project, change.view.label) }
            item { StatusMessage(stringResource(deleteText(change.deleteChats)), error = true) }
            if (assistant && !change.deleteChats) item { Note(R.string.uia_projects_delete_chat) }
        }
    }
}

private fun LazyListScope.updateEffect(change: ProjectMemoryChange.Update, assistant: Boolean) {
    val old = change.view.settings
    val edit = change.edit
    item { ValueLine(R.string.directory_project, change.view.label) }
    if (old != null) {
        edit.readGeneral?.let { item { ChangeLine(R.string.project_memory_read_general, old.readGeneral, it) } }
        edit.includeUnknownOrigin?.let {
            item { ChangeLine(R.string.project_memory_unknown_origin, old.includeUnknownOrigin, it) }
        }
        edit.readProjects?.let { item { ChangeLine(R.string.project_memory_read_projects, old.readProjects, it) } }
        edit.released?.let { item { ChangeLine(R.string.project_memory_released, old.released, it) } }
    }
    edit.sources?.let { wanted ->
        for (source in wanted.filterNot { it in change.view.selected }) {
            item { SourceEffect(R.string.project_memory_source_added, change.labels[source.projectId]) }
        }
        for (source in change.view.selected.filterNot { it in wanted }) {
            item { SourceEffect(R.string.project_memory_source_removed, change.labels[source.projectId]) }
        }
    }
    if (assistant && edit.readGeneral == true) item { Note(R.string.uia_projects_general_recall) }
    if (assistant && (edit.readGeneral == false || edit.readProjects == false)) {
        item { Note(R.string.uia_projects_switch_off) }
    }
    when (edit.released) {
        true -> {
            item { Note(R.string.project_memory_release_effect) }
            item { Note(R.string.project_memory_update_services) }
        }
        false -> item { Note(R.string.project_memory_release_end_effect) }
        null -> Unit
    }
}

private fun LazyListScope.createdResult(
    stage: ProjectMemoryStage.Created,
    onHost: Boolean,
    model: ProjectMemoryModel,
    openChat: (String, String) -> Boolean,
    openProject: (String) -> Unit,
) {
    val session = stage.sessionId
    item {
        StatusMessage(
            if (session != null) stringResource(R.string.project_memory_created, stage.label)
            else stringResource(R.string.project_memory_created_no_chat, stage.label),
        )
    }
    item {
        Actions {
            if (session != null) {
                Button(
                    onClick = { if (openChat(stage.key, session)) model.close() }, enabled = onHost,
                ) { Text(stringResource(R.string.project_memory_open_chat)) }
            } else {
                Button(onClick = { openProject(stage.key) }, enabled = onHost) {
                    Text(stringResource(R.string.project_memory_open_project))
                }
            }
            CloseButton(model)
        }
    }
}

/** An assistant talks in the conversation of the project, never in a chat of the host. */
private fun LazyListScope.assistantProjectCreated(
    stage: ProjectMemoryStage.Created,
    onHost: Boolean,
    model: ProjectMemoryModel,
    openProject: ((String) -> Boolean)?,
) {
    val project = stage.projectId?.takeIf { stage.isolated }
    item { StatusMessage(stringResource(R.string.project_memory_created, stage.label)) }
    if (!stage.isolated) item { Note(R.string.uia_projects_created_normal) }
    item {
        Actions {
            if (project != null && openProject != null) {
                Button(onClick = { if (openProject(project)) model.close() }, enabled = onHost) {
                    Text(stringResource(R.string.uia_projects_open))
                }
            }
            CloseButton(model)
        }
    }
}

private fun LazyListScope.refusedResult(
    stage: ProjectMemoryStage.Refused,
    onHost: Boolean,
    model: ProjectMemoryModel,
    openProject: (String) -> Unit,
) {
    item { StatusMessage(stringResource(createRefusalText(stage.reason)), error = true) }
    stage.existingLabel?.takeIf(String::isNotBlank)?.let { label ->
        item { ValueLine(R.string.project_memory_existing, label) }
    }
    item {
        Actions {
            stage.existingKey?.let { key ->
                Button(onClick = { openProject(key) }, enabled = onHost) {
                    Text(stringResource(R.string.project_memory_open_project))
                }
            }
            CloseButton(model)
        }
    }
}

/** No button here sends the change again. */
private fun LazyListScope.unknownResult(
    action: ProjectMemoryAction,
    page: ProjectMemoryPage,
    onHost: Boolean,
    model: ProjectMemoryModel,
    connection: HarwConnection,
) {
    val create = action == ProjectMemoryAction.Create
    item {
        StatusMessage(
            stringResource(
                if (create) R.string.project_memory_create_unknown else R.string.project_memory_change_unknown,
            ),
            error = true,
        )
    }
    if (page is ProjectMemoryPage.Project) {
        readAgain(model, connection)
        return
    }
    item {
        Actions {
            Button(
                onClick = {
                    connection.refreshProjects()
                    connection.refreshSessions()
                    model.close()
                },
                enabled = onHost,
            ) { Text(stringResource(R.string.directory_refresh_projects)) }
            CloseButton(model)
        }
    }
}

@Composable
private fun CloseButton(model: ProjectMemoryModel) {
    TextButton(onClick = model::close) { Text(stringResource(R.string.project_memory_close)) }
}

@Composable
private fun NoticeLine(notice: ProjectMemoryNotice) {
    StatusMessage(
        notice.detail?.let { stringResource(notice.text, it) } ?: stringResource(notice.text),
        error = notice.error,
    )
}

@Composable
private fun Heading(@StringRes text: Int) {
    Text(
        stringResource(text),
        Modifier.padding(top = 6.dp).semantics { heading() },
        style = MaterialTheme.typography.titleSmall,
    )
}

@Composable
private fun Note(@StringRes text: Int) = Note(stringResource(text))

@Composable
private fun Note(text: String) {
    Text(
        text, style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@Composable
private fun ValueLine(@StringRes name: Int, value: String) {
    Text(
        stringResource(R.string.project_memory_value, stringResource(name), value),
        style = MaterialTheme.typography.bodyMedium,
    )
}

@Composable
private fun ChangeLine(@StringRes name: Int, old: Boolean, new: Boolean) {
    Text(
        stringResource(R.string.project_memory_changed, stringResource(name), onOff(old), onOff(new)),
        style = MaterialTheme.typography.bodyMedium,
    )
}

@Composable
private fun SourceEffect(@StringRes text: Int, label: String?) {
    Text(
        stringResource(text, label ?: stringResource(R.string.project_memory_source_unnamed)),
        style = MaterialTheme.typography.bodyMedium,
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun Actions(content: @Composable () -> Unit) {
    FlowRow(Modifier.padding(top = 6.dp), horizontalArrangement = Arrangement.spacedBy(10.dp)) { content() }
}

@Composable
private fun ChoiceLine(@StringRes title: Int, @StringRes text: Int, selected: Boolean, onClick: () -> Unit) {
    Row(
        Modifier.fillMaxWidth()
            .selectable(selected = selected, role = Role.RadioButton, onClick = onClick)
            .padding(vertical = 6.dp),
        horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        RadioButton(selected = selected, onClick = null)
        Column(Modifier.weight(1f)) {
            Text(stringResource(title), style = MaterialTheme.typography.bodyMedium)
            Note(text)
        }
    }
}

/** The whole line is one control, so that a screen reader says its text and its state together. */
@Composable
private fun SwitchLine(text: String, checked: Boolean, detail: String? = null, onChange: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth()
            .toggleable(checked, role = Role.Switch, onValueChange = onChange)
            .padding(vertical = 6.dp),
        horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text(text, style = MaterialTheme.typography.bodyMedium)
            if (detail != null) Note(detail)
        }
        Switch(checked, onCheckedChange = null)
    }
}

@Composable
private fun SourceLine(row: ProjectSourceRow, enabled: Boolean, onChange: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth()
            .toggleable(row.selected, enabled = enabled, role = Role.Checkbox, onValueChange = onChange)
            .padding(vertical = 6.dp),
        horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        Checkbox(row.selected, onCheckedChange = null, enabled = enabled)
        Column(Modifier.weight(1f)) {
            Text(
                row.label ?: stringResource(R.string.project_memory_source_unnamed),
                style = MaterialTheme.typography.bodyMedium,
            )
            if (!row.listed) Note(R.string.project_memory_source_gone)
        }
    }
}
