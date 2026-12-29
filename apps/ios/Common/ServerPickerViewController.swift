import StarportCore
import UIKit

final class ServerPickerViewController: UITableViewController {
    private let servers: [SavedServer]
    private let onPick: (SavedServer) -> Void

    init(_ servers: [SavedServer], title: String, onPick: @escaping (SavedServer) -> Void) {
        self.servers = servers
        self.onPick = onPick
        super.init(style: .insetGrouped)
        self.title = title
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func viewDidLoad() {
        super.viewDidLoad()
        tableView.register(UITableViewCell.self, forCellReuseIdentifier: "server")
        guard servers.isEmpty else { return }
        var content = UIContentUnavailableConfiguration.empty()
        content.image = UIImage(systemName: "server.rack")
        content.text = String(localized: "No Servers")
        content.secondaryText = String(localized: "Open Starport and connect to a server first.")
        contentUnavailableConfiguration = content
    }

    override func viewWillAppear(_ animated: Bool) {
        super.viewWillAppear(animated)
        navigationController?.setToolbarHidden(true, animated: animated)
    }

    override func tableView(_ tableView: UITableView, numberOfRowsInSection section: Int) -> Int { servers.count }

    override func tableView(_ tableView: UITableView, cellForRowAt indexPath: IndexPath) -> UITableViewCell {
        let cell = tableView.dequeueReusableCell(withIdentifier: "server", for: indexPath)
        let server = servers[indexPath.row]
        var content = UIListContentConfiguration.subtitleCell()
        content.text = server.title
        content.secondaryText = server.subtitle
        content.secondaryTextProperties.color = .secondaryLabel
        content.image = UIImage(systemName: server.symbol)
        content.imageProperties.tintColor = server.chosenColor?.color
        cell.contentConfiguration = content
        cell.accessoryType = .disclosureIndicator
        return cell
    }

    override func tableView(_ tableView: UITableView, didSelectRowAt indexPath: IndexPath) {
        onPick(servers[indexPath.row])
    }
}
