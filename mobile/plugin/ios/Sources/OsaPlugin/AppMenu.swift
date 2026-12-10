import MessageUI
import SafariServices
import Tauri
import UIKit

/// 举报单、App 菜单要的东西（lib.rs 的 report_args）：哪台服务器、哪个对话、回复的文字、收举报的邮箱、帮助和隐私政策的地址
struct AppInfoArgs: Decodable {
    let server: String
    let chat: String?
    let text: String?
    let zh: Bool
    let email: String
    let privacy: String
    let support: String
    let rect: PageRect?
}

/// 按钮在网页里的位置（CSS 像素，就是 WKWebView 里的点）：iPad 上弹框指着它
struct PageRect: Decodable {
    let x: Double
    let y: Double
    let w: Double
    let h: Double
}

/// 上架要的几样（App Store 审核指南 1.2、5.1.1、5.1.2）：举报 Bot 的回复、“AI 和你的数据”说明、隐私政策。
/// 网页里的“举报”和对话顶栏的 ⓘ（lib.rs 的 APP_UI）调到这里；连接页的“隐私政策”“帮助”调 openSafari。
/// 文字跟着手机的语言（zh 由 Rust 那边定，和连接页一样）
extension OsaPlugin {
    /// 一条回复下面的“举报”
    @objc public func report(_ invoke: Invoke) throws {
        let a = try invoke.parseArgs(AppInfoArgs.self)
        DispatchQueue.main.async {
            if let top = AppUI.top(self.manager.viewController) { AppUI.report(a, from: top, anchor: self.web) }
            invoke.resolve()
        }
    }

    /// 对话顶栏的 ⓘ：菜单弹出来就返回，选了什么在这里处理（“切换服务器”走网页同样的 osaDesktop.switchServer）
    @objc public func appMenu(_ invoke: Invoke) throws {
        let a = try invoke.parseArgs(AppInfoArgs.self)
        DispatchQueue.main.async {
            defer { invoke.resolve() }
            guard let top = AppUI.top(self.manager.viewController) else { return }
            let web = self.web
            let sheet = UIAlertController(title: "Open Super Agent", message: a.server, preferredStyle: .actionSheet)
            sheet.addAction(UIAlertAction(title: L(a.zh, "举报问题…", "Report a problem…"), style: .default) { _ in
                AppUI.report(a, from: top, anchor: web)
            })
            sheet.addAction(UIAlertAction(title: L(a.zh, "AI 和你的数据", "AI and your data"), style: .default) { _ in
                AppUI.notice(a.zh, privacy: a.privacy, from: top)
            })
            sheet.addAction(UIAlertAction(title: L(a.zh, "隐私政策", "Privacy Policy"), style: .default) { _ in
                AppUI.safari(a.privacy, from: top)
            })
            sheet.addAction(UIAlertAction(title: L(a.zh, "帮助和联系我们", "Help and contact"), style: .default) { _ in
                AppUI.safari(a.support, from: top)
            })
            sheet.addAction(UIAlertAction(title: L(a.zh, "切换服务器", "Switch server"), style: .default) { _ in
                web?.evaluateJavaScript("window.osaDesktop && window.osaDesktop.switchServer && window.osaDesktop.switchServer()")
            })
            sheet.addAction(UIAlertAction(title: L(a.zh, "取消", "Cancel"), style: .cancel))
            AppUI.anchor(sheet, a.rect, web: web, in: top)
            top.present(sheet, animated: true)
        }
    }

    /// 连接页上的“隐私政策”“帮助”：App 里的 Safari 页面
    @objc public func openSafari(_ invoke: Invoke) throws {
        let args = try invoke.parseArgs(UrlArgs.self)
        DispatchQueue.main.async {
            if let top = AppUI.top(self.manager.viewController) { AppUI.safari(args.url, from: top) }
            invoke.resolve()
        }
    }
}

func L(_ zh: Bool, _ zhText: String, _ en: String) -> String { zh ? zhText : en }

enum AppUI {
    static func top(_ vc: UIViewController?) -> UIViewController? {
        var v = vc
        while let p = v?.presentedViewController, !p.isBeingDismissed { v = p }
        return v
    }

    /// 说明的正文，和连接页（setup/setup.js 的 notice1、notice2）一样
    static func noticeText(_ zh: Bool) -> String {
        L(zh,
          "你在这个 App 里发的消息、照片和文件会发到你连接的 Open Super Agent 服务器，由服务器主人设置的 AI 模型（比如 DeepSeek 或 OpenAI）处理并写出回复。我们的演示服务器（demo.cclsp.top）用的是 DeepSeek。\n\nApp 的开发者收不到你的对话。AI 的回复可能出错或冒犯人：点回复下面的“举报”或者对话顶上的 ⓘ 告诉我们，举报会在 24 小时内处理。",
          "Messages, photos and files you send in this app go to the Open Super Agent server you connect to. That server has them processed by the AI model its owner set up (for example DeepSeek or OpenAI), which writes the replies. Our demo server (demo.cclsp.top) uses DeepSeek.\n\nThe developer of this app doesn't receive your conversations. AI replies can be wrong or offensive: tap Report under a reply, or ⓘ at the top of a chat, to tell us. We review reports within 24 hours.")
    }

    static func notice(_ zh: Bool, privacy: String, from vc: UIViewController) {
        let alert = UIAlertController(title: L(zh, "AI 和你的数据", "AI and your data"), message: noticeText(zh), preferredStyle: .alert)
        alert.addAction(UIAlertAction(title: L(zh, "隐私政策", "Privacy Policy"), style: .default) { _ in safari(privacy, from: vc) })
        alert.addAction(UIAlertAction(title: L(zh, "好", "OK"), style: .cancel))
        (top(vc) ?? vc).present(alert, animated: true)
    }

    static func safari(_ s: String, from vc: UIViewController) {
        guard let u = URL(string: s), u.scheme == "https" else { return }
        (top(vc) ?? vc).present(SFSafariViewController(url: u), animated: true)
    }

    /// iPad 上动作单是个弹框，要指着点的那个按钮；没有位置就指着屏幕中间
    static func anchor(_ sheet: UIAlertController, _ r: PageRect?, web: UIView?, in vc: UIViewController) {
        guard let pop = sheet.popoverPresentationController else { return }
        if let r, let web, web.window != nil {
            pop.sourceView = web
            pop.sourceRect = CGRect(x: r.x, y: r.y, width: max(r.w, 1), height: max(r.h, 1))
        } else {
            pop.sourceView = vc.view
            pop.sourceRect = CGRect(x: vc.view.bounds.midX, y: vc.view.bounds.midY, width: 1, height: 1)
            pop.permittedArrowDirections = []
        }
    }

    // ---------- 举报 ----------
    /// 先选原因，再写一封发给开发者的邮件（带上服务器、对话和这条回复，发之前用户能看到、能改）
    static func report(_ a: AppInfoArgs, from vc: UIViewController, anchor web: UIView?) {
        let reply = !(a.text ?? "").isEmpty
        let sheet = UIAlertController(
            title: reply ? L(a.zh, "举报这条回复", "Report this response") : L(a.zh, "举报问题", "Report a problem"),
            message: L(a.zh, "告诉开发者哪里不对。举报会在 24 小时内处理。", "Tell the developer what's wrong. Reports are reviewed within 24 hours."),
            preferredStyle: .actionSheet)
        let reasons = [
            ("冒犯、有害或不当的内容", "Offensive, harmful or inappropriate"),
            ("内容错误或误导", "Inaccurate or misleading"),
            ("别的问题", "Something else"),
        ]
        for (zh, en) in reasons {
            sheet.addAction(UIAlertAction(title: L(a.zh, zh, en), style: .default) { _ in mail(a, reason: en, from: vc) })
        }
        sheet.addAction(UIAlertAction(title: L(a.zh, "取消", "Cancel"), style: .cancel))
        anchor(sheet, a.rect, web: web, in: vc)
        (top(vc) ?? vc).present(sheet, animated: true)
    }

    static func appVersion() -> String {
        let info = Bundle.main.infoDictionary ?? [:]
        let v = info["CFBundleShortVersionString"] as? String ?? "?"
        let b = info["CFBundleVersion"] as? String ?? "?"
        return "\(v) (\(b))"
    }

    static func mail(_ a: AppInfoArgs, reason: String, from vc: UIViewController) {
        let subject = "Open Super Agent report: \(reason)"
        var body = L(a.zh, "（可选）补充说明：", "Anything to add (optional):") + "\n\n\n---\n"
        body += "Reason: \(reason)\nServer: \(a.server)\n"
        if let c = a.chat, !c.isEmpty { body += "Chat: \(c)\n" }
        body += "App: \(appVersion()), iOS \(UIDevice.current.systemVersion)\n"
        if let t = a.text, !t.isEmpty { body += "\nResponse:\n\(t)\n" }
        let host = top(vc) ?? vc
        if MFMailComposeViewController.canSendMail() {
            let m = MFMailComposeViewController()
            m.setToRecipients([a.email])
            m.setSubject(subject)
            m.setMessageBody(body, isHTML: false)
            MailDone.shared.zh = a.zh
            m.mailComposeDelegate = MailDone.shared
            host.present(m, animated: true)
            return
        }
        // 没设置“邮件”App：交给别的邮件 App（mailto:）；也打不开就给出邮箱，把举报内容放进剪贴板
        var c = URLComponents()
        c.scheme = "mailto"
        c.path = a.email
        c.queryItems = [URLQueryItem(name: "subject", value: subject), URLQueryItem(name: "body", value: body)]
        let fallback = {
            let alert = UIAlertController(
                title: L(a.zh, "发邮件给我们", "Email us"),
                message: L(a.zh, "请把举报发到 \(a.email)，我们会在 24 小时内处理。", "Please send the report to \(a.email). We review reports within 24 hours."),
                preferredStyle: .alert)
            alert.addAction(UIAlertAction(title: L(a.zh, "复制举报内容", "Copy report"), style: .default) { _ in
                UIPasteboard.general.string = "To: \(a.email)\nSubject: \(subject)\n\n\(body)"
            })
            alert.addAction(UIAlertAction(title: L(a.zh, "好", "OK"), style: .cancel))
            host.present(alert, animated: true)
        }
        guard let url = c.url else { return fallback() }
        UIApplication.shared.open(url) { ok in if !ok { fallback() } }
    }
}

/// 邮件写完：关掉写邮件的页面；发出去了就说一声谢谢
final class MailDone: NSObject, MFMailComposeViewControllerDelegate {
    static let shared = MailDone()
    var zh = false

    func mailComposeController(_ controller: MFMailComposeViewController, didFinishWith result: MFMailComposeResult, error: Error?) {
        let zh = self.zh
        let host = controller.presentingViewController
        controller.dismiss(animated: true) {
            guard result == .sent, let host else { return }
            let alert = UIAlertController(
                title: L(zh, "谢谢，举报已发出", "Thanks for the report"),
                message: L(zh, "我们会在 24 小时内处理。", "We review reports within 24 hours."),
                preferredStyle: .alert)
            alert.addAction(UIAlertAction(title: L(zh, "好", "OK"), style: .cancel))
            host.present(alert, animated: true)
        }
    }
}
