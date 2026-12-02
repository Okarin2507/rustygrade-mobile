package dev.okarin.rustygrade.ui.components

import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import dev.okarin.rustygrade.ui.theme.Orbit
import dev.okarin.rustygrade.ui.theme.OrbitType
import dev.okarin.rustygrade.ui.theme.hud
import dev.okarin.rustygrade.ui.theme.label

/** The `WARNING` confirmation used before destructive actions. */
@Composable
fun ConfirmDialog(
    message: String,
    confirmLabel: String,
    onConfirm: () -> Unit,
    onDismiss: () -> Unit,
    title: String = "WARNING",
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        shape = Orbit.shapes.dialog,
        containerColor = Orbit.Raised,
        title = {
            Text(
                label(title),
                color = Orbit.Danger,
                style = OrbitType.DialogTitle,
            )
        },
        text = { Text(message, color = Orbit.Text, style = OrbitType.Input) },
        confirmButton = {
            TextButton(onClick = onConfirm) {
                Text(hud(confirmLabel), color = Orbit.Danger, style = OrbitType.Button)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text(hud("CANCEL"), color = Orbit.TextDim, style = OrbitType.Button) }
        },
    )
}
