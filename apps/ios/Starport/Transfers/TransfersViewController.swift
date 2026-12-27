import StarportCore
import UIKit

final class TransfersViewController: UICollectionViewController {
    private let app: AppContext
    private let observers = Observers()
    private var source: UICollectionViewDiffableDataSource<Int, ObjectIdentifier>!

    init(app: AppContext) {
        self.app = app
        super.init(collectionViewLayout: UICollectionViewFlowLayout())
        title = String(localized: "Transfers")
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    static func present(from controller: UIViewController, app: AppContext) {
        let navigation = UINavigationController(rootViewController: TransfersViewController(app: app))
        navigation.modalPresentationStyle = .formSheet
        navigation.sheetPresentationController?.detents = [.medium(), .large()]
        navigation.sheetPresentationController?.prefersGrabberVisible = true
        controller.topmost.present(navigation, animated: true)
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        var list = UICollectionLayoutListConfiguration(appearance: .plain)
        list.trailingSwipeActionsConfigurationProvider = { [weak self] in self?.swipeActions(at: $0) }
        collectionView.collectionViewLayout = UICollectionViewCompositionalLayout.list(using: list)
        let row = UICollectionView.CellRegistration<TransferCell, ObjectIdentifier> { [weak self] cell, _, id in
            guard let self, let transfer = transfer(id) else { return }
            cell.onAction = { [weak self] in self?.mainAction(for: transfer)?.run() }
            cell.show(transfer, mainAction(for: transfer))
        }
        source = .init(collectionView: collectionView) { $0.dequeueConfiguredReusableCell(using: row, for: $1, item: $2) }
        navigationItem.rightBarButtonItem = UIBarButtonItem(
            systemItem: .done, primaryAction: UIAction { [weak self] _ in self?.dismiss(animated: true) })
        navigationItem.leftBarButtonItem = UIBarButtonItem(
            image: UIImage(systemName: "ellipsis.circle"), menu: UIMenu(children: [
                // Made anew every time it is opened.
                UIDeferredMenuElement.uncached { [weak self] done in done(self?.forAll() ?? []) }
            ]))
        navigationItem.leftBarButtonItem?.accessibilityLabel = String(localized: "More")
        observers.observe(TransferCenter.didChange, from: app.transfers) { [weak self] _ in self?.reload() }
        observers.observe(TransferCenter.didProgress, from: app.transfers) { [weak self] _ in self?.updateVisible() }
        reload()
    }

    private func transfer(_ id: ObjectIdentifier) -> Transfer? {
        app.transfers.transfers.first { ObjectIdentifier($0) == id }
    }

    private func reload() {
        let transfers = app.transfers.transfers
        var snapshot = NSDiffableDataSourceSnapshot<Int, ObjectIdentifier>()
        snapshot.appendSections([0])
        snapshot.appendItems(transfers.map(ObjectIdentifier.init))
        source.apply(snapshot, animatingDifferences: view.window != nil)
        updateVisible()
        navigationItem.leftBarButtonItem?.isEnabled = !transfers.isEmpty
        var nothing = UIContentUnavailableConfiguration.empty()
        nothing.image = UIImage(systemName: "arrow.up.arrow.down")
        nothing.text = String(localized: "No Transfers")
        contentUnavailableConfiguration = transfers.isEmpty ? nothing : nil
    }

    private func updateVisible() {
        for index in collectionView.indexPathsForVisibleItems {
            guard let transfer = source.itemIdentifier(for: index).flatMap(transfer) else { continue }
            (collectionView.cellForItem(at: index) as? TransferCell)?.show(transfer, mainAction(for: transfer))
        }
    }

    // MARK: What can be done

    fileprivate struct Action {
        let title: String
        let symbol: String
        var isDestructive = false
        let run: () -> Void

        var menu: UIAction {
            UIAction(
                title: title, image: UIImage(systemName: symbol), attributes: isDestructive ? .destructive : []
            ) { _ in run() }
        }
    }

    private func forAll() -> [UIMenuElement] {
        let center = app.transfers
        var actions: [Action] = []
        if center.canPauseAny {
            actions.append(Action(title: String(localized: "Pause All"), symbol: "pause") { center.pauseAll() })
        }
        if center.canResumeAny {
            actions.append(Action(title: String(localized: "Resume All"), symbol: "play") { center.resumeAll() })
        }
        if center.transfers.contains(where: \.isClearable) {
            actions.append(Action(title: String(localized: "Clear Finished"), symbol: "checklist") { center.clearFinished() })
        }
        return actions.map(\.menu)
    }

    /// What the button next to it does.
    private func mainAction(for transfer: Transfer) -> Action? {
        let center = app.transfers
        if transfer.canPause {
            return Action(title: String(localized: "Pause"), symbol: "pause.circle.fill") { transfer.pause() }
        }
        if transfer.canResume {
            return Action(title: String(localized: "Resume"), symbol: "play.circle.fill") { center.retry(transfer) }
        }
        if transfer.canRetry {
            return Action(title: String(localized: "Try Again"), symbol: "arrow.clockwise.circle.fill") {
                center.retry(transfer)
            }
        }
        return transfer.isOver ? nil : stop(transfer)
    }

    private func stop(_ transfer: Transfer) -> Action {
        Action(title: String(localized: "Stop"), symbol: "xmark.circle.fill", isDestructive: true) { transfer.cancel() }
    }

    override func collectionView(
        _ collectionView: UICollectionView, contextMenuConfigurationForItemsAt indexes: [IndexPath], point: CGPoint
    ) -> UIContextMenuConfiguration? {
        guard indexes.count == 1, let transfer = source.itemIdentifier(for: indexes[0]).flatMap(transfer) else {
            return nil
        }
        return UIContextMenuConfiguration(actionProvider: { [weak self] _ in self?.menu(for: transfer) })
    }

    private func menu(for transfer: Transfer) -> UIMenu {
        let center = app.transfers
        let details = Action(title: String(localized: "Show Details"), symbol: "info.circle") { [weak self] in
            self?.showDetails(of: transfer)
        }
        var order: [Action] = []
        if transfer.canBeMoved {
            let isFirst = transfer.isPrioritized
            order.append(
                Action(
                    title: isFirst ? String(localized: "Don't Transfer First") : String(localized: "Transfer First"),
                    symbol: isFirst ? "arrow.down.to.line" : "arrow.up.to.line"
                ) { center.prioritize(transfer, !isFirst) })
        }
        if center.canShift(transfer, up: true) {
            order.append(
                Action(title: String(localized: "Move Up"), symbol: "arrow.up") { center.shift(transfer, up: true) })
        }
        if center.canShift(transfer, up: false) {
            order.append(
                Action(title: String(localized: "Move Down"), symbol: "arrow.down") { center.shift(transfer, up: false) })
        }
        let end = transfer.isOver
            ? Action(title: String(localized: "Remove from List"), symbol: "minus.circle") { center.remove(transfer) }
            : stop(transfer)
        let main = mainAction(for: transfer).flatMap { $0.title == end.title ? nil : $0 }
        let groups = [[details] + (main.map { [$0] } ?? []), order, [end]].filter { !$0.isEmpty }
        return UIMenu(children: groups.map { UIMenu(options: .displayInline, children: $0.map(\.menu)) })
    }

    private func showDetails(of transfer: Transfer) {
        navigationController?.pushViewController(TransferViewController(app: app, transfer: transfer), animated: true)
    }

    override func collectionView(_ collectionView: UICollectionView, shouldSelectItemAt index: IndexPath) -> Bool {
        source.itemIdentifier(for: index).flatMap(transfer) != nil
    }

    override func collectionView(_ collectionView: UICollectionView, didSelectItemAt index: IndexPath) {
        collectionView.deselectItem(at: index, animated: true)
        guard let transfer = source.itemIdentifier(for: index).flatMap(transfer) else { return }
        let files = transfer.isOver ? files(of: transfer) : []
        if transfer.isOver, !transfer.problems.isEmpty {
            let alert = UIAlertController(
                title: TransferStatus(transfer).title, message: transfer.problems.prefix(30).joined(separator: "\n\n"),
                preferredStyle: .alert)
            alert.addAction(UIAlertAction(title: String(localized: "OK"), style: .cancel))
            if transfer.canRetry {
                let retry = UIAlertAction(title: String(localized: "Try Again"), style: .default) { [app] _ in
                    app.transfers.retry(transfer)
                }
                alert.addAction(retry)
                alert.preferredAction = retry
            }
            present(alert, animated: true)
        } else if files.isEmpty {
            showDetails(of: transfer)
        } else {
            let sheet = UIActivityViewController(activityItems: files, applicationActivities: nil)
            sheet.popoverPresentationController?.sourceView = collectionView.cellForItem(at: index)
            present(sheet, animated: true)
        }
    }

    private func files(of transfer: Transfer) -> [URL] {
        transfer.savedFiles.filter { FileManager.default.fileExists(atPath: $0.path) }
    }

    private func swipeActions(at index: IndexPath) -> UISwipeActionsConfiguration? {
        guard let transfer = source.itemIdentifier(for: index).flatMap(transfer) else { return nil }
        let isOver = transfer.isOver
        let action = UIContextualAction(
            style: .destructive, title: isOver ? String(localized: "Remove") : String(localized: "Stop")
        ) { [app] _, _, done in
            if isOver { app.transfers.remove(transfer) } else { transfer.cancel() }
            done(isOver)
        }
        return UISwipeActionsConfiguration(actions: [action])
    }
}

/// What there is in one of them, and how far along each is.
private final class TransferViewController: UICollectionViewController {
    /// Which place it has, and nothing for how many there are that are not mentioned.
    private typealias Row = Int?

    private let transfer: Transfer
    private let observers = Observers()
    private var source: UICollectionViewDiffableDataSource<Int, Row>!
    private var contents = TransferParts()
    private var loading: Task<Void, Never>?
    /// Whether something has changed since `loading` began.
    private var isOutdated = false
    /// Nobody scrolls through more than this.
    private static let most = 200

    init(app: AppContext, transfer: Transfer) {
        self.transfer = transfer
        super.init(collectionViewLayout: UICollectionViewFlowLayout())
        title = String(localized: "Details")
        for name in [TransferCenter.didChange, TransferCenter.didProgress] {
            observers.observe(name, from: app.transfers) { [weak self] _ in self?.load() }
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func viewDidLoad() {
        super.viewDidLoad()
        var list = UICollectionLayoutListConfiguration(appearance: .insetGrouped)
        list.headerMode = .supplementary
        list.trailingSwipeActionsConfigurationProvider = { [weak self] in self?.swipeActions(at: $0) }
        collectionView.collectionViewLayout = UICollectionViewCompositionalLayout.list(using: list)
        collectionView.allowsSelection = false
        let row = UICollectionView.CellRegistration<UICollectionViewListCell, Row> { [weak self] cell, _, row in
            self?.fill(cell, with: row)
        }
        let header = UICollectionView.SupplementaryRegistration<UICollectionViewListCell>(
            elementKind: UICollectionView.elementKindSectionHeader
        ) { [weak self] cell, _, _ in self?.fill(header: cell) }
        source = .init(collectionView: collectionView) { $0.dequeueConfiguredReusableCell(using: row, for: $1, item: $2) }
        source.supplementaryViewProvider = { $0.dequeueConfiguredReusableSupplementary(using: header, for: $2) }
        load()
    }

    /// One at a time, however often something changes.
    private func load() {
        guard isViewLoaded else { return }
        guard loading == nil else {
            isOutdated = true
            return
        }
        isOutdated = false
        loading = Task { [weak self, transfer] in
            let contents = await TransferParts(transfer, most: Self.most)
            guard let self else { return }
            self.contents = contents
            show()
            try? await Task.sleep(for: .milliseconds(500))
            loading = nil
            if isOutdated { load() }
        }
    }

    private func show() {
        var snapshot = NSDiffableDataSourceSnapshot<Int, Row>()
        snapshot.appendSections([0])
        snapshot.appendItems(contents.parts.indices.map { $0 })
        if contents.others > 0 { snapshot.appendItems([nil]) }
        let known = Set(source.snapshot().itemIdentifiers)
        snapshot.reconfigureItems(snapshot.itemIdentifiers.filter(known.contains))
        source.apply(snapshot, animatingDifferences: false)
        let kind = UICollectionView.elementKindSectionHeader
        let header = collectionView.supplementaryView(forElementKind: kind, at: IndexPath(item: 0, section: 0))
        (header as? UICollectionViewListCell).map(fill(header:))
    }

    private func fill(header cell: UICollectionViewListCell) {
        let status = TransferStatus(transfer)
        var content = UIListContentConfiguration.subtitleCell()
        content.text = status.title
        content.secondaryText = [status.detail, transfer.route].joined(separator: "\n")
        content.secondaryTextProperties.color = .secondaryLabel
        cell.contentConfiguration = content
    }

    private func fill(_ cell: UICollectionViewListCell, with row: Row) {
        var content = UIListContentConfiguration.subtitleCell()
        content.textProperties.lineBreakMode = .byTruncatingMiddle
        content.textProperties.numberOfLines = 2
        cell.accessories = []
        guard let row else {
            content.text = String(localized: "\(contents.others) more items")
            content.textProperties.color = .secondaryLabel
            cell.contentConfiguration = content
            return
        }
        guard contents.parts.indices.contains(row) else { return }
        let part = contents.parts[row]
        content.text = part.name
        content.secondaryText = part.detail
        content.secondaryTextProperties.color = part.isProblem ? .systemOrange : .secondaryLabel
        cell.contentConfiguration = content
        if let progress = part.progress {
            let label = UICellAccessory.LabelOptions(tintColor: .secondaryLabel)
            cell.accessories = [.label(text: progress.formatted(.percent.precision(.fractionLength(0))), options: label)]
        }
    }

    private func swipeActions(at index: IndexPath) -> UISwipeActionsConfiguration? {
        guard let row = source.itemIdentifier(for: index).flatMap(\.self), contents.parts.indices.contains(row),
            let stop = contents.parts[row].stop
        else { return nil }
        let action = UIContextualAction(style: .destructive, title: String(localized: "Stop")) { _, _, done in
            stop()
            done(false)
        }
        return UISwipeActionsConfiguration(actions: [action])
    }
}

private final class TransferCell: UICollectionViewListCell {
    var onAction: () -> Void = {}
    private let icon = UIImageView()
    private let title = UILabel()
    private let detail = UILabel()
    private let bar = UIProgressView(progressViewStyle: .default)
    private lazy var button = UIButton(
        configuration: .plain(), primaryAction: UIAction { [weak self] _ in self?.onAction() })

    override init(frame: CGRect) {
        super.init(frame: frame)
        icon.preferredSymbolConfiguration = .init(textStyle: .title2)
        icon.contentMode = .center
        title.font = .preferredFont(forTextStyle: .subheadline)
        title.adjustsFontForContentSizeCategory = true
        title.numberOfLines = 2
        title.lineBreakMode = .byTruncatingMiddle
        detail.font = .monospacedDigitSystemFont(
            ofSize: UIFont.preferredFont(forTextStyle: .footnote).pointSize, weight: .regular)
        detail.textColor = .secondaryLabel
        detail.numberOfLines = 3
        let text = UIStackView(arrangedSubviews: [title, bar, detail])
        text.axis = .vertical
        text.spacing = 5
        button.configuration?.contentInsets = .init(top: 8, leading: 8, bottom: 8, trailing: 0)
        button.setContentHuggingPriority(.required, for: .horizontal)
        button.setContentCompressionResistancePriority(.required, for: .horizontal)
        let row = UIStackView(arrangedSubviews: [icon, text, button])
        row.alignment = .center
        row.spacing = 12
        row.translatesAutoresizingMaskIntoConstraints = false
        contentView.addSubview(row)
        NSLayoutConstraint.activate([
            icon.widthAnchor.constraint(equalToConstant: 30),
            row.topAnchor.constraint(equalTo: contentView.topAnchor, constant: 11),
            row.bottomAnchor.constraint(equalTo: contentView.bottomAnchor, constant: -11),
            row.leadingAnchor.constraint(equalTo: contentView.layoutMarginsGuide.leadingAnchor),
            row.trailingAnchor.constraint(equalTo: contentView.layoutMarginsGuide.trailingAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    fileprivate func show(_ transfer: Transfer, _ action: TransfersViewController.Action?) {
        let status = TransferStatus(transfer)
        let hasProblems = transfer.needsAttention
        title.text = status.title
        detail.text = status.detail
        bar.isHidden = transfer.isOver
        bar.progress = Float(transfer.progress.fraction ?? 0)
        bar.progressTintColor = transfer.isActive ? nil : .secondaryLabel
        icon.image = UIImage(systemName: hasProblems ? "exclamationmark.triangle.fill" : transfer.direction.symbol)
        icon.tintColor = hasProblems ? .systemOrange : transfer.isActive ? .tintColor : .secondaryLabel
        button.isHidden = action == nil
        button.configuration?.image = action.flatMap { UIImage(systemName: $0.symbol) }
        button.configuration?.baseForegroundColor = .secondaryLabel
        button.accessibilityLabel = action?.title
    }
}
