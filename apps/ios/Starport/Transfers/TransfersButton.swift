import StarportCore
import UIKit

/// How far along transfers are. Only there if there are any.
final class TransfersButton: UIBarButtonItem {
    /// Whether this is the place for it at all.
    var isWanted = true { didSet { update() } }

    private let app: AppContext
    private let observers = Observers()
    private let button = UIButton(configuration: .plain())
    private let track = CAShapeLayer()
    private let ring = CAShapeLayer()

    init(app: AppContext, controller: @escaping () -> UIViewController?) {
        self.app = app
        super.init()
        button.addAction(
            UIAction { [app] _ in controller().map { TransfersViewController.present(from: $0, app: app) } },
            for: .primaryActionTriggered)
        button.configuration?.contentInsets = .zero
        button.frame.size = CGSize(width: 36, height: 36)
        let circle = UIBezierPath(
            arcCenter: CGPoint(x: 18, y: 18), radius: 12, startAngle: -.pi / 2, endAngle: 1.5 * .pi, clockwise: true)
        for layer in [track, ring] {
            layer.path = circle.cgPath
            layer.fillColor = nil
            layer.lineWidth = 2.5
            layer.lineCap = .round
            button.layer.addSublayer(layer)
        }
        NSLayoutConstraint.activate([
            button.widthAnchor.constraint(equalToConstant: 36), button.heightAnchor.constraint(equalToConstant: 36),
        ])
        customView = button
        for name in [TransferCenter.didChange, TransferCenter.didProgress] {
            observers.observe(name, from: app.transfers) { [weak self] _ in self?.update() }
        }
        update()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    private func update() {
        let transfers = app.transfers.transfers
        isHidden = transfers.isEmpty || !isWanted
        guard !isHidden else { return }
        let active = app.transfers.active
        let progress = app.transfers.progress
        let hasProblems = transfers.contains(where: \.needsAttention)
        let isWaiting = transfers.contains { !$0.isOver }
        track.strokeColor = UIColor.tertiaryLabel.resolvedColor(with: button.traitCollection).cgColor
        ring.strokeColor = button.tintColor.cgColor
        track.isHidden = active.isEmpty
        ring.isHidden = active.isEmpty
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        ring.strokeEnd = progress.fraction ?? 0.03
        CATransaction.commit()
        let symbol = active.isEmpty
            ? hasProblems ? "exclamationmark.circle" : "arrow.up.arrow.down.circle" : "arrow.up.arrow.down"
        button.configuration?.image = UIImage(systemName: symbol)
        button.configuration?.preferredSymbolConfigurationForImage = active.isEmpty
            ? .init(textStyle: .body, scale: .large) : .init(pointSize: 9, weight: .bold)
        button.configuration?.baseForegroundColor = active.isEmpty && hasProblems ? .systemOrange : nil
        button.accessibilityLabel = String(localized: "Transfers")
        button.accessibilityValue = active.isEmpty
            ? hasProblems ? String(localized: "With problems")
            : isWaiting ? String(localized: "Waiting…") : String(localized: "Done")
            : progress.fraction?.formatted(.percent.precision(.fractionLength(0)))
    }
}
