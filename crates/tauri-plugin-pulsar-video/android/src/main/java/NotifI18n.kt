package dev.pulsar.video

import android.content.Context

/**
 * Notification strings in the APP's language (tr/en/ru/kk/zh — the JS i18n catalogs),
 * not the device locale: the user can pick a language in Settings that differs from
 * the system one, and notifications must match the rest of the UI. The JS layer
 * pushes its active language via the `set_notif_lang` command whenever it changes;
 * it's persisted in SharedPreferences so services (HostService) read it too.
 * Before the JS layer has pushed a language, the device locale is used when a
 * translation exists for it; English is the default and the fallback.
 * Strings sent to a peer never come from here — they are always English.
 */
object NotifI18n {
    private const val PREFS = "pulsar-notif"
    private const val KEY = "lang"

    fun setLang(ctx: Context, lang: String) {
        ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().putString(KEY, lang).apply()
    }

    fun lang(ctx: Context): String =
        ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getString(KEY, null)
            ?: deviceLanguage()

    private fun deviceLanguage(): String {
        val locale = java.util.Locale.getDefault()
        if (locale.language != "zh") return locale.language
        // Match the web UI until its first notification language sync.
        if (locale.script.isNotEmpty()) return if (locale.script == "Hans") "zh" else "en"
        return when (locale.country) {
            "", "CN", "SG" -> "zh"
            else -> "en"
        }
    }

    fun t(ctx: Context, key: String): String {
        val l = lang(ctx)
        return when (key) {
            "chanRequests" -> when (l) {
                "tr" -> "Bağlantı istekleri"; "ru" -> "Запросы на подключение"
                "zh" -> "连接请求"
                "kk" -> "Қосылу сұраулары"; else -> "Connection requests"
            }
            "reqTitle" -> when (l) {
                "tr" -> "Bağlantı isteği"; "ru" -> "Запрос на подключение"
                "zh" -> "连接请求"
                "kk" -> "Қосылу сұрауы"; else -> "Connection request"
            }
            "reqText" -> when (l) {
                "tr" -> "Onaylamak için dokun"; "ru" -> "Нажмите, чтобы одобрить"
                "zh" -> "点按确认"
                "kk" -> "Мақұлдау үшін түртіңіз"; else -> "Tap to approve"
            }
            "chanHost" -> when (l) {
                "tr" -> "Ekran paylaşımı"; "ru" -> "Трансляция экрана"
                "zh" -> "屏幕共享"
                "kk" -> "Экран бөлісу"; else -> "Screen sharing"
            }
            "chanHostAlert" -> when (l) {
                "tr" -> "Ekran paylaşımı uyarıları"; "ru" -> "Оповещения трансляции экрана"
                "zh" -> "屏幕共享提醒"
                "kk" -> "Экран бөлісу ескертулері"; else -> "Screen sharing alerts"
            }
            "sharing" -> when (l) {
                "tr" -> "Ekran paylaşılıyor"; "ru" -> "Экран транслируется"
                "zh" -> "正在共享屏幕"
                "kk" -> "Экран бөлісілуде"; else -> "Screen is being shared"
            }
            "stopSharing" -> when (l) {
                "tr" -> "Paylaşımı durdur"; "ru" -> "Остановить"
                "zh" -> "停止共享"
                "kk" -> "Тоқтату"; else -> "Stop sharing"
            }
            "projStoppedTitle" -> when (l) {
                "tr" -> "Ekran paylaşımı durdu"; "ru" -> "Трансляция экрана остановлена"
                "zh" -> "屏幕共享已停止"
                "kk" -> "Экран бөлісу тоқтады"; else -> "Screen sharing stopped"
            }
            "projStoppedText" -> when (l) {
                "tr" -> "Paylaşım telefonda durduruldu ve bağlantı kapandı. Biri yeniden bağlandığında izin tekrar istenecek."
                "ru" -> "Трансляция остановлена на телефоне, подключение закрыто. При новом подключении разрешение будет запрошено снова."
                "zh" -> "手机已停止共享屏幕，连接已关闭。下次连接时会再次请求权限。"
                "kk" -> "Бөлісу телефонда тоқтатылды, қосылым жабылды. Қайта қосылғанда рұқсат қайтадан сұралады."
                else -> "Sharing was stopped on the phone and the connection closed. Permission is asked again on the next connection."
            }
            "streamActive" -> when (l) {
                "tr" -> "Uzak oturum aktif"; "ru" -> "Удалённый сеанс активен"
                "zh" -> "远程会话进行中"
                "kk" -> "Қашықтағы сеанс белсенді"; else -> "Remote session active"
            }
            "chanFiles" -> when (l) {
                "tr" -> "Alınan dosyalar"; "ru" -> "Полученные файлы"
                "zh" -> "收到的文件"
                "kk" -> "Алынған файлдар"; else -> "Received files"
            }
            "fileRecvTitle" -> when (l) {
                "tr" -> "Dosya alındı"; "ru" -> "Файл получен"
                "zh" -> "已收到文件"
                "kk" -> "Файл алынды"; else -> "File received"
            }
            "folderRecvTitle" -> when (l) {
                "tr" -> "Klasör alındı"; "ru" -> "Папка получена"
                "zh" -> "已收到文件夹"
                "kk" -> "Қалта алынды"; else -> "Folder received"
            }
            "fileOpen" -> when (l) {
                "tr" -> "Aç"; "ru" -> "Открыть"
                "zh" -> "打开"
                "kk" -> "Ашу"; else -> "Open"
            }
            "fileShare" -> when (l) {
                "tr" -> "Paylaş"; "ru" -> "Поделиться"
                "zh" -> "分享"
                "kk" -> "Бөлісу"; else -> "Share"
            }
            "chanCalls" -> when (l) {
                "tr" -> "Sesli aramalar"; "ru" -> "Голосовые звонки"
                "zh" -> "语音通话"
                "kk" -> "Дауыстық қоңыраулар"; else -> "Voice calls"
            }
            "callInTitle" -> when (l) {
                "tr" -> "Gelen arama"; "ru" -> "Входящий звонок"
                "zh" -> "语音来电"
                "kk" -> "Кіріс қоңырау"; else -> "Incoming call"
            }
            "callActive" -> when (l) {
                "tr" -> "Sesli görüşme sürüyor"; "ru" -> "Идёт голосовой звонок"
                "zh" -> "语音通话中"
                "kk" -> "Дауыстық қоңырау жүріп жатыр"; else -> "Voice call in progress"
            }
            "callInText" -> when (l) {
                "tr" -> "Yanıtlamak için dokun"; "ru" -> "Нажмите, чтобы ответить"
                "zh" -> "点按接听"
                "kk" -> "Жауап беру үшін түртіңіз"; else -> "Tap to answer"
            }
            else -> key
        }
    }
}
