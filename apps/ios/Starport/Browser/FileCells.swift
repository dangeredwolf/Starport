import StarportCore
import UIKit

/// How wide the columns are where there is room for some.
enum Columns {
    static let modified: CGFloat = 190
    static let size: CGFloat = 90
    /// In points. Below this, the details go under the name.
    static let threshold: CGFloat = 640
}

final class FileListCell: UICollectionViewListCell {
    func show(_ item: FileItem, isWide: Bool) {
        let symbol = FileKinds.symbol(for: item)
        var content = UIListContentConfiguration.subtitleCell()
        content.text = item.name
        content.textProperties.numberOfLines = 1
        content.textProperties.lineBreakMode = .byTruncatingMiddle
        let details = [isWide || item.summary.isEmpty ? nil : item.summary, item.location].compactMap(\.self)
        content.secondaryText = details.isEmpty ? nil : details.joined(separator: "\n")
        content.secondaryTextProperties.numberOfLines = max(1, details.count)
        content.secondaryTextProperties.color = .secondaryLabel
        content.secondaryTextProperties.font = .preferredFont(forTextStyle: .footnote)
        content.image = UIImage(systemName: symbol.name)
        content.imageProperties.tintColor = symbol.color
        content.imageProperties.preferredSymbolConfiguration = .init(textStyle: .title3)
        content.imageProperties.reservedLayoutSize = CGSize(width: 34, height: 34)
        contentConfiguration = content
        contentView.alpha = item.isHidden ? 0.6 : 1

        var accessories: [UICellAccessory] = [.multiselect(displayed: .whenEditing)]
        if isWide {
            accessories += [
                Self.column(item.modifiedText ?? "–", width: Columns.modified, alignment: .natural),
                Self.column(item.sizeText ?? "–", width: Columns.size, alignment: .right),
            ]
        }
        if item.isFolder || item.kind == .symlink || isWide {
            // Keeps the columns lined up.
            let isHidden = !item.isFolder
            accessories.append(.disclosureIndicator(displayed: .whenNotEditing, options: .init(isHidden: isHidden)))
        }
        self.accessories = accessories
        accessibilityLabel = [item.name, FileKinds.description(of: item)].joined(separator: ", ")
        accessibilityValue = [item.summary, item.location ?? ""].filter { !$0.isEmpty }.joined(separator: ", ")
    }

    private static func column(_ text: String, width: CGFloat, alignment: NSTextAlignment) -> UICellAccessory {
        let label = UILabel()
        label.text = text
        label.font = .preferredFont(forTextStyle: .subheadline)
        label.adjustsFontForContentSizeCategory = true
        label.textColor = .secondaryLabel
        label.textAlignment = alignment
        // Any taller, and the text would not be level with the name.
        label.frame.size = CGSize(width: width, height: label.intrinsicContentSize.height.rounded(.up))
        return .customView(
            configuration: .init(
                customView: label, placement: .trailing(displayed: .always), reservedLayoutWidth: .custom(width),
                maintainsFixedSize: true))
    }
}

/// Says what a search has left out, and what can be done about it.
final class WarningCell: UICollectionViewListCell {
    static let kind = "warning"

    func show(_ text: String, action: UIAction?) {
        var content = UIListContentConfiguration.cell()
        content.text = text
        content.textProperties.font = .preferredFont(forTextStyle: .footnote)
        content.textProperties.color = .secondaryLabel
        content.image = UIImage(systemName: "exclamationmark.triangle")
        content.imageProperties.tintColor = .secondaryLabel
        content.imageProperties.preferredSymbolConfiguration = .init(textStyle: .footnote)
        contentConfiguration = content
        guard let action else {
            accessories = []
            return
        }
        var style = UIButton.Configuration.plain()
        style.buttonSize = .small
        let button = UIButton(configuration: style, primaryAction: action)
        button.sizeToFit()
        accessories = [
            .customView(configuration: .init(customView: button, placement: .trailing(displayed: .always)))
        ]
    }
}

/// The names of the columns. Tapping one sorts by it.
final class ColumnHeader: UICollectionViewListCell {
    func show(_ order: FileOrder) {
        if #available(iOS 18, *) {
            contentConfiguration = UIListContentConfiguration.header()
        } else {
            contentConfiguration = UIListContentConfiguration.plainHeader()
        }
        let columns: [(FileOrder.Key, CGFloat)] = [
            (.name, 200), (.modified, Columns.modified), (.size, Columns.size),
        ]
        accessories = columns.map { key, width in
            let isMain = order.key == key
            var style = UIButton.Configuration.plain()
            style.contentInsets = .zero
            style.attributedTitle = AttributedString(
                key.title,
                attributes: .init([.font: UIFont.preferredFont(forTextStyle: isMain ? .headline : .subheadline).withSize(13)]))
            style.baseForegroundColor = isMain ? .label : .secondaryLabel
            style.image = isMain ? UIImage(systemName: order.ascending ? "chevron.up" : "chevron.down") : nil
            style.imagePlacement = .trailing
            style.imagePadding = 4
            style.preferredSymbolConfigurationForImage = .init(pointSize: 9, weight: .bold)
            let button = UIButton(configuration: style, primaryAction: UIAction { _ in Preferences.sort(by: key) })
            button.contentHorizontalAlignment = key == .size ? .trailing : .leading
            button.accessibilityLabel = String(localized: "Sort by \(key.title)")
            button.frame.size = CGSize(width: width, height: 28)
            let placement: UICellAccessory.Placement = key == .name ? .leading() : .trailing()
            return .customView(
                configuration: .init(
                    customView: button, placement: placement, reservedLayoutWidth: .custom(width),
                    maintainsFixedSize: true))
        } + [.disclosureIndicator(options: .init(isHidden: true))]
    }
}

final class FileIconCell: UICollectionViewCell {
    private let icon = UIImageView()
    private let name = UILabel()
    private let detail = UILabel()
    private let check = UIImageView()
    private let plate = UIView()

    override init(frame: CGRect) {
        super.init(frame: frame)
        plate.layer.cornerRadius = 14
        plate.layer.cornerCurve = .continuous
        icon.contentMode = .center
        icon.preferredSymbolConfiguration = .init(pointSize: 44, weight: .regular)
        name.font = .preferredFont(forTextStyle: .footnote)
        name.adjustsFontForContentSizeCategory = true
        name.textAlignment = .center
        name.numberOfLines = 2
        name.lineBreakMode = .byTruncatingMiddle
        detail.font = .preferredFont(forTextStyle: .caption2)
        detail.adjustsFontForContentSizeCategory = true
        detail.textColor = .secondaryLabel
        detail.textAlignment = .center
        detail.lineBreakMode = .byTruncatingMiddle
        check.preferredSymbolConfiguration = .init(textStyle: .title3)
        for part in [plate, icon, name, detail, check] {
            part.translatesAutoresizingMaskIntoConstraints = false
            contentView.addSubview(part)
        }
        NSLayoutConstraint.activate([
            plate.topAnchor.constraint(equalTo: contentView.topAnchor),
            plate.leadingAnchor.constraint(equalTo: contentView.leadingAnchor),
            plate.trailingAnchor.constraint(equalTo: contentView.trailingAnchor),
            plate.heightAnchor.constraint(equalToConstant: 84),
            icon.centerXAnchor.constraint(equalTo: plate.centerXAnchor),
            icon.centerYAnchor.constraint(equalTo: plate.centerYAnchor),
            name.topAnchor.constraint(equalTo: plate.bottomAnchor, constant: 4),
            name.leadingAnchor.constraint(equalTo: contentView.leadingAnchor, constant: 2),
            name.trailingAnchor.constraint(equalTo: contentView.trailingAnchor, constant: -2),
            detail.topAnchor.constraint(equalTo: name.bottomAnchor, constant: 1),
            detail.leadingAnchor.constraint(equalTo: name.leadingAnchor),
            detail.trailingAnchor.constraint(equalTo: name.trailingAnchor),
            detail.bottomAnchor.constraint(lessThanOrEqualTo: contentView.bottomAnchor),
            check.trailingAnchor.constraint(equalTo: plate.trailingAnchor, constant: -6),
            check.bottomAnchor.constraint(equalTo: plate.bottomAnchor, constant: -6),
        ])
        isAccessibilityElement = true
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    func show(_ item: FileItem) {
        let symbol = FileKinds.symbol(for: item)
        icon.image = UIImage(systemName: symbol.name)
        icon.tintColor = symbol.color
        name.text = item.name
        detail.text = item.location ?? item.sizeText ?? item.modified?.formatted(date: .abbreviated, time: .omitted)
        contentView.alpha = item.isHidden ? 0.6 : 1
        accessibilityLabel = [item.name, FileKinds.description(of: item)].joined(separator: ", ")
        accessibilityValue = [item.summary, item.location ?? ""].filter { !$0.isEmpty }.joined(separator: ", ")
        accessibilityTraits = .button
    }

    override func updateConfiguration(using state: UICellConfigurationState) {
        super.updateConfiguration(using: state)
        let isMarked = state.isSelected || state.isHighlighted || state.cellDropState == .targeted
        plate.backgroundColor = isMarked ? .tertiarySystemFill : .clear
        check.isHidden = !state.isEditing
        check.image = UIImage(systemName: state.isSelected ? "checkmark.circle.fill" : "circle")
        check.tintColor = state.isSelected ? .tintColor : .tertiaryLabel
    }
}
