import AppKit

#if WRONG_DISTRIBUTION
#error("Use StarportStore with StoreDebug or AppStore, and Starport with Debug or Release.")
#endif

chooseLanguage()
let delegate = AppDelegate()
NSApplication.shared.delegate = delegate
NSApplication.shared.run()
