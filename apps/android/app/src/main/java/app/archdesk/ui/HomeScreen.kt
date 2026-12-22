package app.archdesk.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.text.format.DateUtils
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.IntrinsicSize
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.OffsetMapping
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.TransformedText
import androidx.compose.ui.text.input.VisualTransformation
import app.archdesk.BuildConfig
import app.archdesk.Entry
import app.archdesk.R
import app.archdesk.SessionModel
import kotlinx.coroutines.delay

/** Home: this phone's ID, connect form, favourites / recent, server setting (ArchDesk main window look). */
@Composable
fun HomeScreen(m: SessionModel) {
    var id by remember { mutableStateOf(m.lastId) }
    var password by remember { mutableStateOf(m.book.password(m.lastId) ?: "") }
    // The password belongs to the saved PC, not typed here: it must not stay for another ID.
    var filled by remember { mutableStateOf(password.isNotEmpty()) }
    var remember by remember { mutableStateOf(filled) }
    var serverDialog by remember { mutableStateOf(false) }
    var tab by remember { mutableIntStateOf(if (m.book.all().any { it.favourite }) 0 else 1) }
    var bookVersion by remember { mutableIntStateOf(0) }
    val entries = remember(bookVersion) { m.book.all() }
    val canConnect = !m.busy && id.length == ID_DIGITS && password.isNotEmpty() && m.server.isNotEmpty()
    val connect = {
        if (canConnect) m.connect(id, password, remember)
    }
    Box(
        Modifier
            .fillMaxSize()
            .background(Palette.canvas)
            .systemBarsPadding()
            .imePadding(),
        contentAlignment = Alignment.TopCenter,
    ) {
        Column(
            Modifier
                .widthIn(max = Size.homeW)
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(Space.window),
            verticalArrangement = Arrangement.spacedBy(Space.block),
        ) {
            Header { serverDialog = true }
            MyId(m.myId)
            Card {
                Overline(stringResource(R.string.connect_title))
                Field(
                    label = stringResource(R.string.remote_id),
                    value = id,
                    hint = stringResource(R.string.id_hint),
                    type = KeyboardType.Number,
                    style = Type.monoLg,
                    transform = IdGrouping,
                    imeAction = ImeAction.Next,
                ) { v ->
                    id = v.filter { it.isDigit() }.take(ID_DIGITS)
                    val saved = if (id.length == ID_DIGITS) m.book.password(id) else null
                    if (saved != null || filled) {
                        password = saved ?: ""
                        remember = saved != null
                        filled = saved != null
                    }
                }
                Field(
                    label = stringResource(R.string.password),
                    value = password,
                    hint = stringResource(R.string.password_hint),
                    type = KeyboardType.Password,
                    style = Type.monoMd,
                    hintStyle = Type.body,
                    secret = true,
                    imeAction = ImeAction.Go,
                    onGo = connect,
                ) {
                    password = it
                    filled = false
                }
                CheckRow(stringResource(R.string.remember_password), remember) { remember = it }
                PrimaryButton(
                    text = if (m.busy) stateText(m.state) else stringResource(R.string.connect),
                    busy = m.busy,
                    enabled = canConnect,
                    icon = R.drawable.ic_arrow,
                    onClick = connect,
                )
                if (m.error.isNotEmpty()) {
                    Column(
                        Modifier
                            .fillMaxWidth()
                            .clip(Radius.md)
                            .background(Palette.dangerSoft)
                            .border(Stroke.hairline, Palette.dangerSoftBorder, Radius.md)
                            .padding(Space.controlX),
                        verticalArrangement = Arrangement.spacedBy(Space.inline),
                    ) {
                        Text(m.error, style = Type.small, color = Palette.danger)
                        if (m.canReconnect) {
                            SecondaryButton(stringResource(R.string.reconnect)) { m.reconnect() }
                        }
                        if (m.keyChanged) {
                            SecondaryButton(stringResource(R.string.forget_key), danger = true) { m.forgetHostKey() }
                        }
                    }
                }
            }
            key(bookVersion) {
                AddressBook(
                    entries = entries,
                    tab = tab,
                    onTab = { tab = it },
                    onPick = { e ->
                        id = e.id
                        val pw = m.book.password(e.id)
                        password = pw ?: ""
                        remember = pw != null
                        filled = pw != null
                        if (pw != null && !m.busy && m.server.isNotEmpty()) m.connect(e.id, pw, true)
                    },
                    onStar = { e ->
                        m.book.setFavourite(e.id, !e.favourite)
                        bookVersion++
                    },
                    onRemove = { e ->
                        m.forget(e.id)
                        bookVersion++
                    },
                )
            }
            Text(
                "${stringResource(R.string.server)}: ${m.server.ifEmpty { stringResource(R.string.server_not_set) }}" +
                    "  ·  v${BuildConfig.VERSION_NAME}",
                style = Type.caption,
                color = Palette.text5,
                modifier = Modifier.clickable { serverDialog = true },
            )
        }
        if (serverDialog) ServerDialog(m) { serverDialog = false }
    }
}

private const val ID_DIGITS = 9

/** `123 456 789` grouping for the remote ID field (the value keeps digits only). */
private object IdGrouping : VisualTransformation {
    override fun filter(text: AnnotatedString): TransformedText {
        val d = text.text
        val out = buildString {
            d.forEachIndexed { i, c ->
                if (i == 3 || i == 6) append(' ')
                append(c)
            }
        }
        val map = object : OffsetMapping {
            override fun originalToTransformed(offset: Int) =
                offset + (if (offset > 3) 1 else 0) + (if (offset > 6) 1 else 0)

            override fun transformedToOriginal(offset: Int) =
                (offset - (if (offset > 3) 1 else 0) - (if (offset > 7) 1 else 0)).coerceIn(0, d.length)
        }
        return TransformedText(AnnotatedString(out), map)
    }
}

fun groupId(id: String) = id.chunked(3).joinToString(" ")

@Composable
fun stateText(state: String): String = stringResource(
    when (state) {
        "authenticating" -> R.string.st_authenticating
        "waiting_consent" -> R.string.st_waiting_consent
        "connected" -> R.string.st_connected
        "reconnecting" -> R.string.st_reconnecting
        else -> R.string.st_connecting
    },
)

@Composable
private fun Header(onSettings: () -> Unit) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Box(
            Modifier
                .size(Size.large)
                .clip(Radius.md)
                .background(Palette.accentGradient),
            contentAlignment = Alignment.Center,
        ) {
            AdIcon(R.drawable.ic_monitor, Palette.onAccent)
        }
        Spacer(Modifier.size(Space.controlX))
        Column(Modifier.weight(1f)) {
            Text(stringResource(R.string.app_name), style = Type.title, color = Palette.text)
            Text(stringResource(R.string.tagline), style = Type.small, color = Palette.text4)
        }
        Box(
            Modifier
                .size(Size.default)
                .clip(Radius.md)
                .clickable(onClick = onSettings),
            contentAlignment = Alignment.Center,
        ) {
            AdIcon(R.drawable.ic_gear, Palette.text3, description = stringResource(R.string.settings))
        }
    }
}

@Composable
private fun MyId(myId: String) {
    val ctx = LocalContext.current
    var copied by remember { mutableStateOf(false) }
    LaunchedEffect(copied) {
        if (copied) {
            delay(Dur.COPIED.toLong())
            copied = false
        }
    }
    Column(verticalArrangement = Arrangement.spacedBy(Space.label)) {
        Overline(stringResource(R.string.your_id))
        Row(
            Modifier
                .fillMaxWidth()
                .height(Size.row)
                .clip(Radius.lg)
                .background(Palette.surface)
                .border(Stroke.hairline, Palette.border, Radius.lg)
                .clickable(enabled = myId.isNotEmpty()) {
                    ctx.getSystemService(ClipboardManager::class.java)
                        ?.setPrimaryClip(ClipData.newPlainText("ArchDesk ID", myId))
                    copied = true
                }
                .padding(horizontal = Space.rowX),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                myId.ifEmpty { stringResource(R.string.no_id) },
                style = if (myId.isEmpty()) Type.body else Type.display,
                color = if (myId.isEmpty()) Palette.text4 else Palette.text,
                modifier = Modifier.weight(1f),
            )
            if (myId.isNotEmpty()) {
                AdIcon(
                    if (copied) R.drawable.ic_check else R.drawable.ic_copy,
                    if (copied) Palette.success else Palette.text4,
                    IconSize.s,
                    stringResource(R.string.copy),
                )
            }
        }
    }
}

@Composable
private fun Card(content: @Composable androidx.compose.foundation.layout.ColumnScope.() -> Unit) {
    Column(
        Modifier
            .fillMaxWidth()
            .clip(Radius.lg)
            .background(Palette.surface)
            .border(Stroke.hairline, Palette.border, Radius.lg)
            .padding(Space.window),
        verticalArrangement = Arrangement.spacedBy(Space.field),
        content = content,
    )
}

@Composable
private fun Field(
    label: String,
    value: String,
    hint: String,
    type: KeyboardType,
    style: TextStyle,
    secret: Boolean = false,
    transform: VisualTransformation = VisualTransformation.None,
    imeAction: ImeAction = ImeAction.Default,
    hintStyle: TextStyle = style,
    onGo: () -> Unit = {},
    onChange: (String) -> Unit,
) {
    var shown by remember { mutableStateOf(false) }
    Column(verticalArrangement = Arrangement.spacedBy(Space.label)) {
        Text(label, style = Type.body, color = Palette.text3)
        Row(
            Modifier
                .fillMaxWidth()
                .height(Size.large)
                .clip(Radius.md)
                .background(Palette.inputInset)
                .border(Stroke.hairline, Palette.border, Radius.md)
                .padding(start = Space.controlX),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(Modifier.weight(1f), contentAlignment = Alignment.CenterStart) {
                if (value.isEmpty()) Text(hint, style = hintStyle.copy(color = Palette.text5), maxLines = 1)
                BasicTextField(
                    value = value,
                    onValueChange = onChange,
                    singleLine = true,
                    textStyle = style.copy(color = Palette.text),
                    cursorBrush = SolidColor(Palette.accent),
                    keyboardOptions = KeyboardOptions(keyboardType = type, imeAction = imeAction),
                    keyboardActions = KeyboardActions(onGo = { onGo() }),
                    visualTransformation = when {
                        secret && !shown -> PasswordVisualTransformation()
                        else -> transform
                    },
                    modifier = Modifier.fillMaxWidth(),
                )
            }
            if (secret) {
                Box(
                    Modifier
                        .size(Size.large)
                        .clickable { shown = !shown },
                    contentAlignment = Alignment.Center,
                ) {
                    AdIcon(
                        R.drawable.ic_eye,
                        if (shown) Palette.accent else Palette.text4,
                        IconSize.s,
                        stringResource(R.string.show_password),
                    )
                }
            } else {
                Spacer(Modifier.size(Space.controlX))
            }
        }
    }
}

@Composable
private fun AddressBook(
    entries: List<Entry>,
    tab: Int,
    onTab: (Int) -> Unit,
    onPick: (Entry) -> Unit,
    onStar: (Entry) -> Unit,
    onRemove: (Entry) -> Unit,
) {
    Column(verticalArrangement = Arrangement.spacedBy(Space.s12)) {
        Row(horizontalArrangement = Arrangement.spacedBy(Space.block)) {
            listOf(R.string.favourites, R.string.recent).forEachIndexed { i, s ->
                Column(
                    Modifier
                        .width(IntrinsicSize.Max)
                        .clip(Radius.sm)
                        .clickable { onTab(i) },
                    verticalArrangement = Arrangement.spacedBy(Space.label),
                ) {
                    Text(
                        stringResource(s),
                        style = if (i == tab) Type.bodyStrong else Type.body,
                        color = if (i == tab) Palette.text else Palette.text4,
                    )
                    Box(
                        Modifier
                            .fillMaxWidth()
                            .height(Stroke.focus)
                            .background(if (i == tab) Palette.accent else Palette.canvas),
                    )
                }
            }
        }
        val list = if (tab == 0) entries.filter { it.favourite } else entries.filter { it.lastMs > 0 }
        if (list.isEmpty()) {
            Text(
                stringResource(if (tab == 0) R.string.empty_favourites else R.string.empty_recent),
                style = Type.small,
                color = Palette.text5,
            )
        }
        for (e in list) BookRow(e, { onPick(e) }, { onStar(e) }, { onRemove(e) })
    }
}

@Composable
private fun BookRow(e: Entry, onPick: () -> Unit, onStar: () -> Unit, onRemove: () -> Unit) {
    Row(
        Modifier
            .fillMaxWidth()
            .height(Size.row)
            .clip(Radius.lg)
            .background(Palette.sunken)
            .border(Stroke.hairline, Palette.border, Radius.lg)
            .clickable(onClick = onPick)
            .padding(start = Space.rowX, end = Space.tight),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        AdIcon(if (e.favourite) R.drawable.ic_star_filled else R.drawable.ic_clock, if (e.favourite) Palette.warning else Palette.text4, IconSize.s)
        Spacer(Modifier.size(Space.controlX))
        Column(Modifier.weight(1f)) {
            Text(groupId(e.id), style = Type.monoStrong, color = Palette.text)
            val sub = buildList {
                if (e.lastMs > 0) add(DateUtils.getRelativeTimeSpanString(e.lastMs).toString())
                if (e.sealedPassword != null) add(stringResource(R.string.password_saved))
            }.joinToString(" · ")
            if (sub.isNotEmpty()) Text(sub, style = Type.caption, color = Palette.text4, maxLines = 1)
        }
        RowIcon(
            if (e.favourite) R.drawable.ic_star_filled else R.drawable.ic_star,
            if (e.favourite) Palette.warning else Palette.text4,
            stringResource(if (e.favourite) R.string.remove_favourite else R.string.add_favourite),
            onStar,
        )
        RowIcon(R.drawable.ic_trash, Palette.text4, stringResource(R.string.remove), onRemove)
    }
}

@Composable
private fun RowIcon(icon: Int, tint: androidx.compose.ui.graphics.Color, description: String, onClick: () -> Unit) {
    Box(
        Modifier
            .size(Size.large)
            .clip(Radius.md)
            .clickable(onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        AdIcon(icon, tint, IconSize.s, description)
    }
}

@Composable
private fun ServerDialog(m: SessionModel, onClose: () -> Unit) {
    var server by remember { mutableStateOf(m.server) }
    ModalCard(onDismiss = onClose) {
        Text(stringResource(R.string.server), style = Type.subtitle, color = Palette.text)
        Field(
            label = stringResource(R.string.server),
            value = server,
            hint = stringResource(R.string.server_hint),
            type = KeyboardType.Uri,
            style = Type.body,
        ) { server = it }
        ModalButtons {
            SecondaryButton(stringResource(R.string.cancel), onClick = onClose)
            SecondaryButton(stringResource(R.string.save)) {
                m.changeServer(server)
                onClose()
            }
        }
    }
}
