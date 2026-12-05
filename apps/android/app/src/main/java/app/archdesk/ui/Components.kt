package app.archdesk.ui

import androidx.annotation.DrawableRes
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.Dp

/** A line icon from res/drawable (generated from the desktop icon set), tinted. */
@Composable
fun AdIcon(@DrawableRes id: Int, tint: Color, size: Dp = IconSize.m, description: String? = null) {
    Icon(painterResource(id), contentDescription = description, tint = tint, modifier = Modifier.size(size))
}

/** Section label (`OVERLINE`, accent). */
@Composable
fun Overline(text: String, color: Color = Palette.accent) {
    Text(text.uppercase(), style = Type.overline, color = color)
}

/** Toolbar button over the video: icon, optional active state / badge / danger look. */
@OptIn(ExperimentalFoundationApi::class)
@Composable
fun HudButton(
    @DrawableRes icon: Int,
    description: String,
    active: Boolean = false,
    danger: Boolean = false,
    badge: Boolean = false,
    enabled: Boolean = true,
    onLongClick: (() -> Unit)? = null,
    onClick: () -> Unit,
) {
    val bg = when {
        danger -> Palette.dangerSoft
        active -> Palette.accentSoft
        else -> Color.Transparent
    }
    val tint = when {
        !enabled -> Palette.disabled
        danger -> Palette.danger
        active -> Palette.accent
        else -> Palette.hudText
    }
    Box(
        Modifier
            .size(Size.default)
            .clip(Radius.md)
            .background(bg)
            .combinedClickable(enabled = enabled, onClick = onClick, onLongClick = onLongClick)
            .semantics { contentDescription = description },
        contentAlignment = Alignment.Center,
    ) {
        AdIcon(icon, tint)
        if (badge) {
            Box(
                Modifier
                    .align(Alignment.TopEnd)
                    .padding(Space.tight)
                    .size(Size.dot)
                    .clip(Radius.full)
                    .background(Palette.accent),
            )
        }
    }
}

/** Thin vertical divider inside a HUD pill. */
@Composable
fun HudDivider() {
    Box(
        Modifier
            .padding(horizontal = Space.tight)
            .width(Stroke.hairline)
            .height(Size.small)
            .background(Palette.hudBorder),
    )
}

/** HUD surface (toolbar pill, panels over the video). */
fun Modifier.hud(shape: androidx.compose.ui.graphics.Shape = Radius.lg): Modifier = this
    .clip(shape)
    .background(Palette.hud)
    .border(Stroke.hairline, Palette.hudBorder, shape)

/** Panel card over the video with a title. */
@Composable
fun HudPanel(title: String, modifier: Modifier = Modifier, content: @Composable ColumnScope.() -> Unit) {
    Column(
        modifier
            .widthIn(max = Size.panelW)
            .hud()
            .padding(Space.s16),
        verticalArrangement = Arrangement.spacedBy(Space.s12),
    ) {
        Overline(title, Palette.hudMuted)
        content()
    }
}

/** Segmented control (quality presets), the desktop's `bar-quality` look. */
@Composable
fun Segmented(options: List<String>, selected: Int, onSelect: (Int) -> Unit) {
    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(Space.tight)) {
        options.forEachIndexed { i, label ->
            val on = i == selected
            Box(
                Modifier
                    .weight(1f)
                    .height(Size.default)
                    .clip(Radius.md)
                    .background(if (on) Palette.accentSoft else Palette.control)
                    .border(Stroke.hairline, if (on) Palette.accentSoftBorder else Palette.border, Radius.md)
                    .clickable { onSelect(i) },
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    label,
                    style = if (on) Type.smallStrong else Type.small,
                    color = if (on) Palette.accent else Palette.text2,
                    maxLines = 1,
                )
            }
        }
    }
}

/** Gradient primary button (`Connect`). */
@Composable
fun PrimaryButton(
    text: String,
    busy: Boolean = false,
    enabled: Boolean = true,
    @DrawableRes icon: Int? = null,
    onClick: () -> Unit,
) {
    Row(
        Modifier
            .fillMaxWidth()
            .height(Size.large)
            .clip(Radius.md)
            .background(if (enabled || busy) Palette.accentGradient else SolidColor(Palette.control))
            .clickable(enabled = enabled, onClick = onClick)
            .padding(horizontal = Space.buttonX),
        horizontalArrangement = Arrangement.Center,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (busy) {
            CircularProgressIndicator(
                modifier = Modifier.size(Size.spinner),
                color = Palette.onAccent,
                strokeWidth = Stroke.focus,
            )
            Spacer(Modifier.size(Space.inline))
        } else if (icon != null) {
            AdIcon(icon, if (enabled) Palette.onAccent else Palette.disabled, IconSize.s)
            Spacer(Modifier.size(Space.inline))
        }
        Text(
            text,
            style = Type.buttonLg,
            color = if (enabled || busy) Palette.onAccent else Palette.disabled,
            textAlign = TextAlign.Center,
            maxLines = 1,
        )
    }
}

/** Secondary button (control background). */
@Composable
fun SecondaryButton(text: String, modifier: Modifier = Modifier, danger: Boolean = false, onClick: () -> Unit) {
    Box(
        modifier
            .height(Size.default)
            .clip(Radius.md)
            .background(if (danger) Palette.dangerSoft else Palette.control)
            .border(Stroke.hairline, if (danger) Palette.dangerSoftBorder else Palette.border, Radius.md)
            .clickable(onClick = onClick)
            .padding(horizontal = Space.buttonX),
        contentAlignment = Alignment.Center,
    ) {
        Text(text, style = Type.bodyStrong, color = if (danger) Palette.danger else Palette.text, maxLines = 1)
    }
}

/** Square check box with a label. */
@Composable
fun CheckRow(text: String, checked: Boolean, onChange: (Boolean) -> Unit) {
    Row(
        Modifier
            .clip(Radius.sm)
            .clickable { onChange(!checked) }
            .padding(vertical = Space.tight),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(
            Modifier
                .size(Size.check)
                .clip(Radius.sm)
                .background(if (checked) Palette.accent else Palette.inputInset)
                .border(Stroke.hairline, if (checked) Palette.accent else Palette.border, Radius.sm),
            contentAlignment = Alignment.Center,
        ) {
            if (checked) AdIcon(app.archdesk.R.drawable.ic_check, Palette.onAccent, Size.check)
        }
        Spacer(Modifier.size(Space.inline))
        Text(text, style = Type.body, color = Palette.text3)
    }
}

/** Centered modal card over a scrim (confirmations, server setting). */
@Composable
fun ModalCard(onDismiss: () -> Unit, content: @Composable ColumnScope.() -> Unit) {
    Box(
        Modifier
            .fillMaxSize()
            .background(Palette.scrim)
            .clickable(interactionSource = null, indication = null, onClick = onDismiss),
        contentAlignment = Alignment.Center,
    ) {
        Column(
            Modifier
                .padding(Space.window)
                .widthIn(max = Size.overlayW)
                .fillMaxWidth()
                .clip(Radius.lg)
                .background(Palette.surface)
                .border(Stroke.hairline, Palette.border, Radius.lg)
                .clickable(interactionSource = null, indication = null) {}
                .padding(Space.window),
            verticalArrangement = Arrangement.spacedBy(Space.field),
            content = content,
        )
    }
}

/** Buttons at the bottom of a [ModalCard], right-aligned. */
@Composable
fun ModalButtons(content: @Composable () -> Unit) {
    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(Space.inline, Alignment.End)) {
        content()
    }
}
