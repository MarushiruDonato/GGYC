package io.ggyc.android

internal enum class StatusTone { GOOD, ATTENTION, MUTED }

/** 界面上只显示这几种，分组、文字和颜色与桌面端的 peerlink::presence::StatusGroup 一致。 */
internal enum class StatusGroup(val label: String, val tone: StatusTone, val reachable: Boolean = false) {
    CONNECTED("已连接", StatusTone.GOOD, true),
    ONLINE("在线", StatusTone.GOOD, true),
    BUSY("忙碌", StatusTone.ATTENTION, true),
    CONNECTING("连接中", StatusTone.ATTENTION),
    CHECKING("检测中", StatusTone.ATTENTION),
    OFFLINE("离线", StatusTone.MUTED),
    NEEDS_PAIRING("需重新配对", StatusTone.ATTENTION),
}

/** Wire names match peerlink::presence::DeviceStatus. Never gate connection on this hint.
 *  [detail] 是设备页上补充说明的具体原因。 */
internal enum class DevicePresence(val group: StatusGroup, val detail: String? = null) {
    UNKNOWN(StatusGroup.OFFLINE, "还没有查到对方的状态，仍可以尝试连接。"),
    CHECKING(StatusGroup.CHECKING),
    AVAILABLE(StatusGroup.ONLINE),
    BUSY(StatusGroup.BUSY, "对方正被其他设备控制，暂时接不下新的连接。"),
    TESTING(StatusGroup.BUSY, "对方正在进行网络测试，测完才能连接。"),
    NOT_PAIRED(StatusGroup.NEEDS_PAIRING, "对方没有本机的配对记录。重装或更换设备身份后也可能出现这种情况。"),
    REVOKED(StatusGroup.NEEDS_PAIRING, "对方已取消与本机的配对。本机的设备记录和连接预设已保留。"),
    CONTROLLER_ONLY(StatusGroup.ONLINE, "对方只能用来控制别的电脑，不能被连接。"),
    UNSUPPORTED(StatusGroup.OFFLINE, "对方版本较旧，查不到状态，仍可以尝试连接。"),
    LOCAL_UNAVAILABLE(StatusGroup.OFFLINE, "本机还没连上信令服务，暂时查不到对方的状态。同一局域网内仍可以连接。"),
    RETRYING(StatusGroup.CHECKING, "刚才没有回应，正在再查一次。"),
    UNREACHABLE(StatusGroup.OFFLINE, "对方没有回应，可能已关机、断网或没有打开 GG远程。"),
    CONNECTING(StatusGroup.CONNECTING),
    CONNECTED(StatusGroup.CONNECTED),
    RECONNECTING(StatusGroup.CONNECTING, "网络中断，正在恢复连接。");

    val label: String get() = group.label
    val reachable: Boolean get() = group.reachable
    val pairingNotice: String? get() = detail.takeIf { group == StatusGroup.NEEDS_PAIRING }

    companion object {
        fun fromWire(value: String) = entries.firstOrNull { it.name.equals(value, ignoreCase = true) } ?: UNKNOWN
    }
}

internal fun SessionState.devicePresence(): DevicePresence? = when (phase) {
    Phase.Playing -> DevicePresence.CONNECTED
    Phase.Recovering, Phase.Reconnecting -> DevicePresence.RECONNECTING
    Phase.Connecting -> DevicePresence.CONNECTING
    Phase.Failed, Phase.Ended -> null
}
