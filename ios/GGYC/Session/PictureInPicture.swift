import AVKit

/// 会话画面的画中画。直播画面没有进度，也不能暂停。
final class PictureInPicture: NSObject {
    enum Event { case started, stopped, restore, failed(String) }

    private let controller: AVPictureInPictureController?
    private let changed: (Event) -> Void

    init(_ layer: AVSampleBufferDisplayLayer, automatic: Bool, changed: @escaping (Event) -> Void) {
        self.changed = changed
        let playback = Playback()
        self.playback = playback
        controller = AVPictureInPictureController.isPictureInPictureSupported()
            ? AVPictureInPictureController(contentSource: .init(sampleBufferDisplayLayer: layer, playbackDelegate: playback))
            : nil
        super.init()
        controller?.delegate = self
        controller?.requiresLinearPlayback = true
        self.automatic = automatic
    }

    /// 控制器不持有它。
    private let playback: Playback

    var automatic: Bool {
        get { controller?.canStartPictureInPictureAutomaticallyFromInline ?? false }
        set { controller?.canStartPictureInPictureAutomaticallyFromInline = newValue }
    }
    var possible: Bool { controller?.isPictureInPicturePossible ?? false }

    func start() { controller?.startPictureInPicture() }
    func stop() { if controller?.isPictureInPictureActive == true { controller?.stopPictureInPicture() } }

    private final class Playback: NSObject, AVPictureInPictureSampleBufferPlaybackDelegate {
        func pictureInPictureController(_ controller: AVPictureInPictureController, setPlaying playing: Bool) {}
        func pictureInPictureControllerTimeRangeForPlayback(_ controller: AVPictureInPictureController) -> CMTimeRange {
            CMTimeRange(start: .negativeInfinity, duration: .positiveInfinity)
        }
        func pictureInPictureControllerIsPlaybackPaused(_ controller: AVPictureInPictureController) -> Bool { false }
        func pictureInPictureController(
            _ controller: AVPictureInPictureController, didTransitionToRenderSize size: CMVideoDimensions) {}
        func pictureInPictureController(
            _ controller: AVPictureInPictureController, skipByInterval interval: CMTime,
            completion: @escaping @Sendable () -> Void) { completion() }
    }
}

extension PictureInPicture: AVPictureInPictureControllerDelegate {
    func pictureInPictureControllerWillStartPictureInPicture(_ controller: AVPictureInPictureController) { changed(.started) }
    func pictureInPictureControllerDidStopPictureInPicture(_ controller: AVPictureInPictureController) { changed(.stopped) }
    func pictureInPictureController(
        _ controller: AVPictureInPictureController, failedToStartPictureInPictureWithError error: any Error
    ) { changed(.failed(error.localizedDescription)) }
    func pictureInPictureController(
        _ controller: AVPictureInPictureController,
        restoreUserInterfaceForPictureInPictureStopWithCompletionHandler done: @escaping (Bool) -> Void
    ) {
        changed(.restore)
        done(true)
    }
}
