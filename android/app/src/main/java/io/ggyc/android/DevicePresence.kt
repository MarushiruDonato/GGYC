package io.ggyc.android

/** Wire names match peerlink::presence::DeviceStatus. Never gate connection on this hint. */
internal enum class DevicePresence(val label: String, val reachable: Boolean = false) {
    UNKNOWN("状态未知"),
    CHECKING("检测中"),
    AVAILABLE("在线 · 空闲", true),
    BUSY("在线 · 忙碌", true),
    TESTING("在线 · 测速中", true),
    NOT_PAIRED("需重新配对"),
    REVOKED("对方已取消配对"),
    CONTROLLER_ONLY("在线 · 仅主控", true),
    UNSUPPORTED("旧版 · 状态未知"),
    LOCAL_UNAVAILABLE("本机信令未就绪"),
    RETRYING("等待复查"),
    UNREACHABLE("暂不可达"),
    CONNECTING("连接中"),
    CONNECTED("已连接", true),
    RECONNECTING("恢复连接中");

    val pairingNotice: String? get() = when (this) {
        REVOKED -> "对方已取消与本机的配对。本机的设备记录和连接预设已保留。"
        NOT_PAIRED -> "对方没有本机的配对记录。重装或更换设备身份后也可能出现这种情况。"
        else -> null
    }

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
