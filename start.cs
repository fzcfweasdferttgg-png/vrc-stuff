using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Globalization;
using System.IO;
using System.Reflection;
using System.Threading;
using System.Windows.Forms;
using System.Web.Script.Serialization;
using Microsoft.Win32;

// Portable launcher for PuriPuly-heart. Actions: run, run with debug,
// maintenance (user data cleanup, python runtime temp cleanup), exit.
// All paths are resolved relative to this exe; the folder name is not fixed.
// UI language follows Windows (35 languages embedded). Visual style follows
// the classic start.cs launcher. Source is UTF-8: compile with /codepage:65001.
//
// Public user modes use human labels — Development environment and Full
// installation. Ready is not a separate user mode: it is the technical
// packed/publication state between them (a Compact mode is reserved for
// future modular development). The native tool reports the matching
// machine states development/ready/unpacked (plus ordinary);
// "hybrid" is not a standard-v1 state anymore. A prepared Ready state
// is observed "ready" with prepared_cache:true, and a legacy
// raw var/state/mode=hybrid folder reports selected/observed "ready" with
// legacy_selected_mode:"hybrid", a healthy prepared cache, and only the
// Ready self-prepare/repair action. Existing folders in the legacy Hybrid
// state therefore work as a prepared Ready state, not as an error.
//   Development environment: no always-visible state section. A separate
//     "Installation state" item opens the transition choices (the packed
//     Ready publication or Full) only when the user asks. The main window
//     performs no background state work at startup.
//   Ready (packed publication state): opening the launcher shows the
//     preparation choice only while the explicit first-run flag
//     (var/state/launcher.json, first_run_ready) is set AND a cheap status
//     probe still reports native first_run; a disagreement invalidates the
//     flag. Choices: Full installation (default), staying packed with the
//     cache prepared now (the Ready self-target), or Development
//     environment. Continue performs the selected preparation and returns
//     to the main window; Launch and Launch with debug stay manual and are
//     never automatic.
//   Full installation: terminal; state controls are hidden entirely;
//     Launch/Debug run directly from the ordinary payload.
// Packed cache prepare/repair is the Ready self-target
// (transition-standard <root> ready, no --yes); Development→Ready retires
// the payload and requires confirmation. Flags only accelerate compatible
// GUI decisions and never replace the native tool's physical/deep
// verification: they are written only from fresh native status after a
// successful transition, transitions and explicit checks always query the
// native tool, and clearing the cache rebuilds the prepared Ready cache
// only on an explicit user action, never through background hashing at
// startup.
// Mutations use tools/portable_runtime.exe (production, never receives
// --fixture, no environment gate) when present; otherwise the development
// build only behind the explicit PURIPULY_PORTABLE_FIXTURE=1 test gate and
// only it ever receives --fixture.
static class Program
{
    const string LauncherVersion = "1.5.0-exp";
    const string DevelopmentStateOptIn = "PURIPULY_PORTABLE_STATE_DEV";
    // Explicit test-only gate: only when this equals "1" may the experimental
    // launcher pass --fixture to the development state tool. Real installations
    // never set it, and fixture status is never inferred from a path.
    const string FixtureGateOptIn = "PURIPULY_PORTABLE_FIXTURE";

    static string[] T;
    static Process startedProc;
    static bool startedDebug;
    static Color BG, BG2, BG3, FG, FG2, FG3;
    static Color ACCENT_PINK, ACCENT_GREEN, ACCENT_BLUE, ACCENT_YELLOW, ACCENT_RED;

    static bool IsDarkTheme()
    {
        try
        {
            using (var key = Registry.CurrentUser.OpenSubKey(@"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"))
            {
                if (key != null)
                {
                    object val = key.GetValue("AppsUseLightTheme");
                    if (val is int) return (int)val == 0;
                }
            }
        }
        catch { }
        return true;
    }

    static void InitColors(bool dark)
    {
        if (dark)
        {
            BG = Color.FromArgb(28, 28, 32);
            BG2 = Color.FromArgb(36, 36, 40);
            BG3 = Color.FromArgb(44, 44, 48);
            FG = Color.FromArgb(230, 230, 230);
            FG2 = Color.FromArgb(170, 170, 178);
            FG3 = Color.FromArgb(160, 160, 170);
            ACCENT_PINK = Color.FromArgb(240, 128, 180);
            ACCENT_GREEN = Color.FromArgb(100, 230, 140);
            ACCENT_BLUE = Color.FromArgb(130, 180, 255);
            ACCENT_YELLOW = Color.FromArgb(255, 200, 80);
            ACCENT_RED = Color.FromArgb(255, 120, 120);
        }
        else
        {
            BG = Color.FromArgb(242, 242, 246);
            BG2 = Color.FromArgb(230, 230, 236);
            BG3 = Color.FromArgb(218, 218, 226);
            FG = Color.FromArgb(30, 30, 30);
            FG2 = Color.FromArgb(70, 70, 78);
            FG3 = Color.FromArgb(100, 100, 110);
            ACCENT_PINK = Color.FromArgb(200, 60, 120);
            ACCENT_GREEN = Color.FromArgb(40, 160, 80);
            ACCENT_BLUE = Color.FromArgb(50, 100, 200);
            ACCENT_YELLOW = Color.FromArgb(180, 130, 20);
            ACCENT_RED = Color.FromArgb(200, 50, 50);
        }
    }

    // Translations: lang|run|run_debug|maint|exit|back|clean_data|clean_cache|
    // tip_run|tip_run_debug|tip_maint|tip_exit|tip_clean_data|tip_clean_cache|
    // tip_back|confirm_data|confirm_cache|confirm_title|done|done_errors|
    // err_not_found|err_launch
    const string RES = @"
ru|Запустить|Запустить с дебагом|Обслуживание|Выход|Назад|Очистить пользовательские данные|Очистить временные файлы исполнения Python|Запуск программы без дополнительных окон|Запуск с консолью рантайма Python и отладочными элементами интерфейса|Очистка данных и временных файлов без запуска программы|Закрыть лаунчер|Удалить содержимое data_user: настройки, модели, секреты, логи|Удалить __pycache__ (скомпилированный код) — используйте после изменения кода|Вернуться в главное меню|Удалить все пользовательские данные? Настройки, модели и секреты будут потеряны.|Удалить все временные файлы исполнения Python?|Подтверждение|Готово.|Готово. Ошибок:|Не найден:|Ошибка запуска
en|Launch|Launch with debug|Maintenance|Exit|Back|Clear user data|Clear Python runtime temporary files|Start the program without extra windows|Start with the Python runtime console and debug UI controls|Clear data and temporary files without starting the program|Close the launcher|Delete data_user contents: settings, models, secrets, logs|Delete __pycache__ (compiled code) — use after changing code|Return to the main menu|Delete all user data? Settings, models and secrets will be lost.|Delete all Python runtime temporary files?|Confirmation|Done.|Done. Errors:|Not found:|Launch error
de|Starten|Mit Debug starten|Wartung|Beenden|Zurück|Benutzerdaten löschen|Temporäre Python-Laufzeitdateien löschen|Programm ohne zusätzliche Fenster starten|Mit Python-Laufzeitkonsole und Debug-Oberflächenelementen starten|Daten und temporäre Dateien ohne Programmstart löschen|Launcher schließen|Inhalt von data_user löschen: Einstellungen, Modelle, Geheimnisse, Protokolle|__pycache__ (kompilierter Code) löschen — nach Codeänderungen verwenden|Zurück zum Hauptmenü|Alle Benutzerdaten löschen? Einstellungen, Modelle und Geheimnisse gehen verloren.|Alle temporären Python-Laufzeitdateien löschen?|Bestätigung|Fertig.|Fertig. Fehler:|Nicht gefunden:|Startfehler
fr|Lancer|Lancer avec débogage|Maintenance|Quitter|Retour|Effacer les données utilisateur|Effacer les fichiers temporaires d'exécution Python|Démarrer le programme sans fenêtres supplémentaires|Démarrer avec la console Python et les contrôles de débogage|Effacer les données et fichiers temporaires sans démarrer le programme|Fermer le lanceur|Supprimer le contenu de data_user : paramètres, modèles, secrets, journaux|Supprimer __pycache__ (code compilé) — à utiliser après modification du code|Retour au menu principal|Supprimer toutes les données utilisateur ? Paramètres, modèles et secrets seront perdus.|Supprimer tous les fichiers temporaires d'exécution Python ?|Confirmation|Terminé.|Terminé. Erreurs :|Introuvable :|Erreur de lancement
es|Iniciar|Iniciar con depuración|Mantenimiento|Salir|Volver|Borrar datos de usuario|Borrar archivos temporales de ejecución de Python|Iniciar el programa sin ventanas adicionales|Iniciar con la consola de Python y controles de depuración|Borrar datos y archivos temporales sin iniciar el programa|Cerrar el lanzador|Eliminar el contenido de data_user: ajustes, modelos, secretos, registros|Eliminar __pycache__ (código compilado) — usar tras cambiar el código|Volver al menú principal|¿Eliminar todos los datos de usuario? Se perderán ajustes, modelos y secretos.|¿Eliminar todos los archivos temporales de ejecución de Python?|Confirmación|Hecho.|Hecho. Errores:|No encontrado:|Error de inicio
it|Avvia|Avvia con debug|Manutenzione|Esci|Indietro|Elimina dati utente|Elimina file temporanei di esecuzione Python|Avvia il programma senza finestre aggiuntive|Avvia con la console Python e i controlli di debug|Elimina dati e file temporanei senza avviare il programma|Chiudi il launcher|Elimina il contenuto di data_user: impostazioni, modelli, segreti, log|Elimina __pycache__ (codice compilato) — usare dopo le modifiche al codice|Torna al menu principale|Eliminare tutti i dati utente? Impostazioni, modelli e segreti andranno persi.|Eliminare tutti i file temporanei di esecuzione Python?|Conferma|Fatto.|Fatto. Errori:|Non trovato:|Errore di avvio
pt|Iniciar|Iniciar com depuração|Manutenção|Sair|Voltar|Limpar dados do utilizador|Limpar ficheiros temporários de execução do Python|Iniciar o programa sem janelas adicionais|Iniciar com a consola do Python e controlos de depuração|Limpar dados e ficheiros temporários sem iniciar o programa|Fechar o lançador|Apagar o conteúdo de data_user: definições, modelos, segredos, registos|Apagar __pycache__ (código compilado) — usar após alterar o código|Voltar ao menu principal|Apagar todos os dados do utilizador? As definições, modelos e segredos serão perdidos.|Apagar todos os ficheiros temporários de execução do Python?|Confirmação|Concluído.|Concluído. Erros:|Não encontrado:|Erro ao iniciar
nl|Starten|Starten met foutopsporing|Onderhoud|Afsluiten|Terug|Gebruikersgegevens wissen|Tijdelijke Python-bestanden wissen|Programma starten zonder extra vensters|Starten met Python-console en foutopsporingsbediening|Gegevens en tijdelijke bestanden wissen zonder het programma te starten|Launcher sluiten|Inhoud van data_user verwijderen: instellingen, modellen, geheimen, logboeken|__pycache__ (gecompileerde code) verwijderen — gebruik na codewijzigingen|Terug naar het hoofdmenu|Alle gebruikersgegevens verwijderen? Instellingen, modellen en geheimen gaan verloren.|Alle tijdelijke Python-bestanden verwijderen?|Bevestiging|Voltooid.|Voltooid. Fouten:|Niet gevonden:|Startfout
pl|Uruchom|Uruchom z debugowaniem|Konserwacja|Zakończ|Wstecz|Wyczyść dane użytkownika|Wyczyść tymczasowe pliki środowiska Python|Uruchom program bez dodatkowych okien|Uruchom z konsolą Pythona i elementami debugowania|Wyczyść dane i pliki tymczasowe bez uruchamiania programu|Zamknij launcher|Usuń zawartość data_user: ustawienia, modele, sekrety, dzienniki|Usuń __pycache__ (skompilowany kod) — użyj po zmianie kodu|Wróć do menu głównego|Usunąć wszystkie dane użytkownika? Ustawienia, modele i sekrety zostaną utracone.|Usunąć wszystkie tymczasowe pliki środowiska Python?|Potwierdzenie|Gotowe.|Gotowe. Błędy:|Nie znaleziono:|Błąd uruchamiania
tr|Başlat|Hata ayıklama ile başlat|Bakım|Çıkış|Geri|Kullanıcı verilerini temizle|Python çalışma zamanı geçici dosyalarını temizle|Programı ek penceresiz başlat|Python çalışma zamanı konsolu ve hata ayıklama kontrolleriyle başlat|Programı başlatmadan verileri ve geçici dosyaları temizle|Başlatıcıyı kapat|data_user içeriğini sil: ayarlar, modeller, sırlar, günlükler|__pycache__ (derlenmiş kod) sil — kod değişikliklerinden sonra kullan|Ana menüye dön|Tüm kullanıcı verileri silinsin mi? Ayarlar, modeller ve sırlar kaybolacak.|Tüm Python çalışma zamanı geçici dosyaları silinsin mi?|Onay|Tamam.|Tamam. Hatalar:|Bulunamadı:|Başlatma hatası
ar|تشغيل|تشغيل مع التصحيح|الصيانة|خروج|رجوع|مسح بيانات المستخدم|مسح الملفات المؤقتة لتشغيل Python|تشغيل البرنامج بدون نوافذ إضافية|التشغيل مع وحدة تحكم Python وعناصر التصحيح|مسح البيانات والملفات المؤقتة بدون تشغيل البرنامج|إغلاق المشغّل|حذف محتويات data_user: الإعدادات والنماذج والأسرار والسجلات|حذف __pycache__ (الشيفرة المترجمة) — استخدمه بعد تعديل الشيفرة|العودة إلى القائمة الرئيسية|حذف جميع بيانات المستخدم؟ سيتم فقدان الإعدادات والنماذج والأسرار.|حذف جميع الملفات المؤقتة لتشغيل Python؟|تأكيد|تم.|تم. الأخطاء:|غير موجود:|خطأ في التشغيل
el|Εκκίνηση|Εκκίνηση με εντοπισμό σφαλμάτων|Συντήρηση|Έξοδος|Πίσω|Καθαρισμός δεδομένων χρήστη|Καθαρισμός προσωρινών αρχείων Python|Εκκίνηση του προγράμματος χωρίς επιπλέον παράθυρα|Εκκίνηση με κονσόλα Python και στοιχεία εντοπισμού σφαλμάτων|Καθαρισμός δεδομένων και προσωρινών αρχείων χωρίς εκκίνηση του προγράμματος|Κλείσιμο του εκκινητή|Διαγραφή περιεχομένων data_user: ρυθμίσεις, μοντέλα, μυστικά, αρχεία καταγραφής|Διαγραφή __pycache__ (μεταγλωττισμένος κώδικας) — χρησιμοποιήστε μετά αλλαγές κώδικα|Επιστροφή στο κύριο μενού|Διαγραφή όλων των δεδομένων χρήστη; Οι ρυθμίσεις, τα μοντέλα και τα μυστικά θα χαθούν.|Διαγραφή όλων των προσωρινών αρχείων Python;|Επιβεβαίωση|Έτοιμο.|Έτοιμο. Σφάλματα:|Δεν βρέθηκε:|Σφάλμα εκκίνησης
bg|Стартиране|Стартиране с дебъг|Поддръжка|Изход|Назад|Изчистване на потребителските данни|Изчистване на временните файлове на Python|Стартиране на програмата без допълнителни прозорци|Стартиране с конзола на Python и елементи за дебъг|Изчистване на данни и временни файлове без стартиране на програмата|Затваряне на стартера|Изтриване на съдържанието на data_user: настройки, модели, тайни, логове|Изтриване на __pycache__ (компилиран код) — използвайте след промени на кода|Обратно към главното меню|Изтриване на всички потребителски данни? Настройките, моделите и тайните ще бъдат загубени.|Изтриване на всички временни файлове на Python?|Потвърждение|Готово.|Готово. Грешки:|Не е намерено:|Грешка при стартиране
uk|Запустити|Запустити з налагодженням|Обслуговування|Вихід|Назад|Очистити дані користувача|Очистити тимчасові файли виконання Python|Запуск програми без додаткових вікон|Запуск з консоллю Python та елементами налагодження|Очищення даних і тимчасових файлів без запуску програми|Закрити лаунчер|Видалити вміст data_user: налаштування, моделі, секрети, журнали|Видалити __pycache__ (скомпільований код) — використовуйте після зміни коду|Повернутися до головного меню|Видалити всі дані користувача? Налаштування, моделі та секрети буде втрачено.|Видалити всі тимчасові файли виконання Python?|Підтвердження|Готово.|Готово. Помилок:|Не знайдено:|Помилка запуску
cs|Spustit|Spustit s laděním|Údržba|Konec|Zpět|Smazat uživatelská data|Smazat dočasné soubory běhu Pythonu|Spustit program bez dalších oken|Spustit s konzolí Pythonu a ladicími prvky|Smazat data a dočasné soubory bez spuštění programu|Zavřít spouštěč|Smazat obsah data_user: nastavení, modely, tajemství, protokoly|Smazat __pycache__ (zkompilovaný kód) — použijte po změně kódu|Zpět do hlavního menu|Smazat všechna uživatelská data? Nastavení, modely a tajemství budou ztraceny.|Smazat všechny dočasné soubory běhu Pythonu?|Potvrzení|Hotovo.|Hotovo. Chyby:|Nenalezeno:|Chyba spuštění
sk|Spustiť|Spustiť s ladením|Údržba|Koniec|Späť|Odstrániť používateľské údaje|Odstrániť dočasné súbory behu Pythonu|Spustiť program bez ďalších okien|Spustiť s konzolou Pythonu a ladiacimi prvkami|Odstrániť údaje a dočasné súbory bez spustenia programu|Zavrieť spúšťač|Odstrániť obsah data_user: nastavenia, modely, tajomstvá, protokoly|Odstrániť __pycache__ (skompilovaný kód) — použite po zmene kódu|Späť do hlavného menu|Odstrániť všetky používateľské údaje? Nastavenia, modely a tajomstvá budú stratené.|Odstrániť všetky dočasné súbory behu Pythonu?|Potvrdenie|Hotovo.|Hotovo. Chyby:|Nenájdené:|Chyba spustenia
hu|Indítás|Indítás hibakereséssel|Karbantartás|Kilépés|Vissza|Felhasználói adatok törlése|Python futtatórendszer ideiglenes fájljainak törlése|A program indítása további ablakok nélkül|Indítás a Python konzollal és hibakeresési vezérlőkkel|Adatok és ideiglenes fájlok törlése a program indítása nélkül|Az indító bezárása|A data_user tartalmának törlése: beállítások, modellek, titkok, naplók|A __pycache__ (fordított kód) törlése — kódmódosítás után használja|Vissza a főmenübe|Törli az összes felhasználói adatot? A beállítások, modellek és titkok elvesznek.|Törli az összes Python ideiglenes fájlt?|Megerősítés|Kész.|Kész. Hibák:|Nem található:|Indítási hiba
ro|Lansare|Lansare cu depanare|Întreținere|Ieșire|Înapoi|Ștergere date utilizator|Ștergere fișiere temporare de execuție Python|Pornește programul fără ferestre suplimentare|Pornește cu consola Python și controale de depanare|Șterge datele și fișierele temporare fără a porni programul|Închide lansatorul|Șterge conținut data_user: setări, modele, secrete, jurnale|Șterge __pycache__ (cod compilat) — folosiți după modificarea codului|Înapoi la meniul principal|Ștergi toate datele utilizator? Setările, modelele și secretele vor fi pierdute.|Ștergi toate fișierele temporare de execuție Python?|Confirmare|Gata.|Gata. Erori:|Negăsit:|Eroare de lansare
da|Start|Start med fejlfinding|Vedligeholdelse|Afslut|Tilbage|Ryd brugerdata|Ryd midlertidige Python-filer|Start programmet uden ekstra vinduer|Start med Python-konsollen og fejlfindingskontroller|Ryd data og midlertidige filer uden at starte programmet|Luk launcher|Slet indholdet af data_user: indstillinger, modeller, hemmeligheder, logfiler|Slet __pycache__ (kompileret kode) — brug efter ændringer i koden|Tilbage til hovedmenuen|Slet alle brugerdata? Indstillinger, modeller og hemmeligheder vil gå tabt.|Slet alle midlertidige Python-filer?|Bekræftelse|Færdig.|Færdig. Fejl:|Ikke fundet:|Startfejl
no|Start|Start med feilsøking|Vedlikehold|Avslutt|Tilbake|Tøm brukerdata|Tøm midlertidige Python-filer|Start programmet uten ekstra vinduer|Start med Python-konsollen og feilsøkingskontroller|Tøm data og midlertidige filer uten å starte programmet|Lukk lanseringen|Slett innholdet i data_user: innstillinger, modeller, hemmeligheter, logger|Slett __pycache__ (kompilert kode) — bruk etter endringer i koden|Tilbake til hovedmenyen|Slette alle brukerdata? Innstillinger, modeller og hemmeligheter vil gå tapt.|Slette alle midlertidige Python-filer?|Bekreftelse|Ferdig.|Ferdig. Feil:|Ikke funnet:|Startfeil
sv|Starta|Starta med felsökning|Underhåll|Avsluta|Tillbaka|Rensa användardata|Rensa temporära Python-filer|Starta programmet utan extra fönster|Starta med Python-konsolen och felsökningskontroller|Rensa data och temporära filer utan att starta programmet|Stäng startprogrammet|Radera innehållet i data_user: inställningar, modeller, hemligheter, loggar|Radera __pycache__ (kompilerad kod) — använd efter kodändringar|Tillbaka till huvudmenyn|Radera all användardata? Inställningar, modeller och hemligheter går förlorade.|Radera alla temporära Python-filer?|Bekräftelse|Klart.|Klart. Fel:|Hittades inte:|Startfel
fi|Käynnistä|Käynnistä vianhakutilassa|Ylläpito|Poistu|Takaisin|Tyhjennä käyttäjätiedot|Tyhjennä Pythonin väliaikaiset tiedostot|Käynnistä ilman lisää ikkunoita|Käynnistä Python-konsolin ja vianhallintasäätimien kanssa|Tyhjennä tiedot ja väliaikaiset tiedostot käynnistämättä ohjelmaa|Sulje käynnistin|Poista data_userin sisältö: asetukset, mallit, salaiset tiedot, lokit|Poista __pycache__ (käännetty koodi) — käytä koodin muutosten jälkeen|Takaisin päävalikkoon|Poistetaanko kaikki käyttäjätiedot? Asetukset, mallit ja salaiset tiedot katoavat.|Poistetaanko kaikki Pythonin väliaikaiset tiedostot?|Vahvistus|Valmis.|Valmis. Virheet:|Ei löytynyt:|Käynnistysvirhe
et|Käivita|Käivita silumisega|Hooldus|Välju|Tagasi|Kustuta kasutajaandmed|Kustuta Pythoni ajutised failid|Käivita programm ilma lisakentadeta|Käivita Pythoni konsooli ja silumisjuhtelementidega|Kustuta andmed ja ajutised failid ilma programmi käivitamata|Sulge käiviti|Kustuta data_user sisu: sätted, mudelid, saladused, logid|Kustuta __pycache__ (kompileeritud kood) — kasuta pärast koodi muutmist|Tagasi põhimenüüsse|Kustutada kõik kasutajaandmed? Sätted, mudelid ja saladused lähevad kaotsi.|Kustutada kõik Pythoni ajutised failid?|Kinnitus|Valmis.|Valmis. Vead:|Ei leitud:|Käivitusviga
lv|Palaist|Palaist ar atkļūdošanu|Apkope|Iziet|Atpakaļ|Notīrīt lietotāja datus|Notīrīt Python pagaidu failus|Palaist programmu bez papildu logiem|Palaist ar Python konsoli un atkļūdošanas vadīklām|Notīrīt datus un pagaidu failus, nepalaižot programmu|Aizvērt palaidēju|Dzēst data_user saturu: iestatījumus, modeļus, noslēpumus, žurnālus|Dzēst __pycache__ (kompilēto kodu) — lietot pēc kodu izmaiņām|Atpakaļ uz galveno izvēlni|Dzēst visus lietotāja datus? Iestatījumi, modeļi un noslēpumi tiks zaudēti.|Dzēst visus Python pagaidu failus?|Apstiprinājums|Gatavs.|Gatavs. Kļūdas:|Nav atrasts:|Palaišanas kļūda
lt|Paleisti|Paleisti su derinimu|Priežiūra|Išeiti|Atgal|Išvalyti naudotojo duomenis|Išvalyti Python laikinus failus|Paleisti programą be papildomų langų|Paleisti su Python konsole ir derinimo valdikliais|Išvalyti duomenis ir laikinus failus nepaleidžiant programos|Uždaryti paleistuvę|Ištrinti data_user turinį: nustatymus, modelius, paslaptis, žurnalus|Ištrinti __pycache__ (kompiliuotą kodą) — naudoti pakeitus kodą|Atgal į pagrindinį meniu|Ištrinti visus naudotojo duomenis? Nustatymai, modeliai ir paslaptys bus prarasti.|Ištrinti visus Python laikinus failus?|Patvirtinimas|Baigta.|Baigta. Klaidos:|Nerasta:|Paleidimo klaida
hi|चलाएँ|डिबग के साथ चलाएँ|रखरखाव|बाहर निकलें|वापस|उपयोगकर्ता डेटा साफ़ करें|Python रनटाइम अस्थायी फ़ाइलें साफ़ करें|बिना अतिरिक्त विंडो के प्रोग्राम चलाएँ|Python कंसोल और डिबग नियंत्रणों के साथ चलाएँ|प्रोग्राम चलाए बिना डेटा और अस्थायी फ़ाइलें साफ़ करें|लॉन्चर बंद करें|data_user की सामग्री हटाएँ: सेटिंग्स, मॉडल, रहस्य, लॉग|__pycache__ (संकलित कोड) हटाएँ — कोड बदलने के बाद उपयोग करें|मुख्य मेनू पर लौटें|सभी उपयोगकर्ता डेटा हटाएँ? सेटिंग्स, मॉडल और रहस्य नष्ट हो जाएँगे।|सभी Python अस्थायी फ़ाइलें हटाएँ?|पुष्टि|हो गया।|हो गया। त्रुटियाँ:|नहीं मिला:|चलाने में त्रुटि
th|เริ่มทำงาน|เริ่มพร้อมดีบัก|บำรุงรักษา|ออก|ย้อนกลับ|ล้างข้อมูลผู้ใช้|ล้างไฟล์ชั่วคราวของ Python|เริ่มโปรแกรมโดยไม่มีหน้าต่างเพิ่มเติม|เริ่มพร้อมคอนโซล Python และตัวควบคุมดีบัก|ล้างข้อมูลและไฟล์ชั่วคราวโดยไม่เริ่มโปรแกรม|ปิดตัวเรียกใช้|ลบเนื้อหาของ data_user: การตั้งค่า โมเดล ความลับ บันทึก|ลบ __pycache__ (โค้ดที่คอมไพล์แล้ว) — ใช้หลังแก้ไขโค้ด|กลับไปเมนูหลัก|ลบข้อมูลผู้ใช้ทั้งหมดหรือไม่? การตั้งค่า โมเดล และความลับจะหายไป|ลบไฟล์ชั่วคราวของ Python ทั้งหมดหรือไม่?|ยืนยัน|เสร็จสิ้น|เสร็จสิ้น ข้อผิดพลาด:|ไม่พบ:|ข้อผิดพลาดในการเริ่ม
vi|Khởi chạy|Khởi chạy với gỡ lỗi|Bảo trì|Thoát|Quay lại|Xóa dữ liệu người dùng|Xóa tệp tạm của Python|Khởi động chương trình mà không có cửa sổ phụ|Khởi động với bảng điều khiển Python và điều khiển gỡ lỗi|Xóa dữ liệu và tệp tạm mà không khởi động chương trình|Đóng trình khởi chạy|Xóa nội dung data_user: cài đặt, mô hình, bí mật, nhật ký|Xóa __pycache__ (mã đã biên dịch) — dùng sau khi sửa mã|Quay lại menu chính|Xóa toàn bộ dữ liệu người dùng? Cài đặt, mô hình và bí mật sẽ bị mất.|Xóa toàn bộ tệp tạm của Python?|Xác nhận|Xong.|Xong. Lỗi:|Không tìm thấy:|Lỗi khởi chạy
id|Jalankan|Jalankan dengan debug|Pemeliharaan|Keluar|Kembali|Hapus data pengguna|Hapus file sementara runtime Python|Jalankan program tanpa jendela tambahan|Jalankan dengan konsol Python dan kontrol debug|Hapus data dan file sementara tanpa menjalankan program|Tutup peluncur|Hapus isi data_user: pengaturan, model, rahasia, log|Hapus __pycache__ (kode terkompilasi) — gunakan setelah mengubah kode|Kembali ke menu utama|Hapus semua data pengguna? Pengaturan, model, dan rahasia akan hilang.|Hapus semua file sementara Python?|Konfirmasi|Selesai.|Selesai. Kesalahan:|Tidak ditemukan:|Kesalahan menjalankan
ms|Lancar|Lancar dengan nyahpepijat|Penyelenggaraan|Keluar|Kembali|Kosongkan data pengguna|Kosongkan fail sementara Python|Lancar program tanpa tetingkap tambahan|Lancar dengan konsol Python dan kawalan nyahpepijat|Kosongkan data dan fail sementara tanpa menjalankan program|Tutup pelancar|Padam kandungan data_user: tetapan, model, rahsia, log|Padam __pycache__ (kod dikompilasi) — guna selepas menukar kod|Kembali ke menu utama|Padam semua data pengguna? Tetapan, model dan rahsia akan hilang.|Padam semua fail sementara Python?|Pengesahan|Selesai.|Selesai. Ralat:|Tidak dijumpai:|Ralat pelancaran
ca|Inicia|Inicia amb depuració|Manteniment|Surt|Enrere|Esborra les dades d'usuari|Esborra els fitxers temporals d'execució de Python|Inicia el programa sense finestres addicionals|Inicia amb la consola de Python i els controls de depuració|Esborra dades i fitxers temporals sense iniciar el programa|Tanca el llançador|Suprimeix el contingut de data_user: configuració, models, secrets, registres|Suprimeix __pycache__ (codi compilat) — fes-lo servir després de canviar el codi|Torna al menú principal|Suprimir totes les dades d'usuari? Es perdran la configuració, els models i els secrets.|Suprimir tots els fitxers temporals de Python?|Confirmació|Fet.|Fet. Errors:|No s'ha trobat:|Error d'inici
zh-CN|启动|调试模式启动|维护|退出|返回|清除用户数据|清除 Python 运行时临时文件|启动程序，不显示额外窗口|带 Python 控制台和调试控件启动|不启动程序，清理数据和临时文件|关闭启动器|删除 data_user 内容：设置、模型、密钥、日志|删除 __pycache__（已编译代码）——修改代码后使用|返回主菜单|删除所有用户数据？设置、模型和密钥将丢失。|删除所有 Python 运行时临时文件？|确认|完成。|完成。错误：|未找到：|启动错误
zh-TW|啟動|偵錯模式啟動|維護|結束|返回|清除使用者資料|清除 Python 執行時期暫存檔|啟動程式，不顯示額外視窗|帶 Python 主控台和偵錯控制項啟動|不啟動程式，清除資料與暫存檔|關閉啟動器|刪除 data_user 內容：設定、密鑰、記錄|刪除 __pycache__（已編譯程式碼）——修改程式碼後使用|返回主選單|刪除所有使用者資料？設定、模型和密鑰將遺失。|刪除所有 Python 執行時期暫存檔？|確認|完成。|完成。錯誤：|找不到：|啟動錯誤
ja|起動|デバッグで起動|メンテナンス|終了|戻る|ユーザーデータを削除|Python 実行時一時ファイルを削除|余分なウィンドウなしでプログラムを起動|Python コンソールとデバッグ操作を表示して起動|プログラムを起動せずにデータと一時ファイルを削除|ランチャーを閉じる|data_user の内容を削除: 設定、モデル、シークレット、ログ|__pycache__ (コンパイル済みコード) を削除 — コード変更後に使用|メインメニューに戻る|すべてのユーザーデータを削除しますか? 設定、モデル、シークレットは失われます。|すべての Python 一時ファイルを削除しますか?|確認|完了。|完了。エラー:|見つかりません:|起動エラー
ko|실행|디버그로 실행|유지 관리|종료|뒤로|사용자 데이터 삭제|Python 실행 임시 파일 삭제|추가 창 없이 프로그램 실행|Python 콘솔과 디버그 컨트롤과 함께 실행|프로그램 실행 없이 데이터와 임시 파일 삭제|실행기 닫기|data_user 내용 삭제: 설정, 모델, 비밀, 로그|__pycache__(컴파일된 코드) 삭제 — 코드 변경 후 사용|기본 메뉴로 돌아가기|모든 사용자 데이터를 삭제할까요? 설정, 모델, 비밀이 사라집니다.|모든 Python 임시 파일을 삭제할까요?|확인|완료.|완료. 오류:|찾을 수 없음:|실행 오류
";

    // Cache cleanup: lang|clean_cache_folder|tip_cache_folder|confirm_cache_folder
    const string RES2 = @"
ru|Очистить кэш|Удалить содержимое папки cache: скачанные пакеты, кэши клиентов, временные файлы|Удалить всё содержимое папки cache? Это пересоздаваемые кэши, они восстановятся автоматически.|Программа завершилась с ошибкой (код {0}). Для диагностики запустите с дебагом.|Некоторые файлы заняты — закройте программу и повторите.
en|Clear cache|Delete the contents of the cache folder: downloaded packages, client caches, temp files|Delete all contents of the cache folder? These are regenerable caches and will be recreated automatically.|The program exited with an error (code {0}). Launch with debug for diagnostics.|Some files are in use — close the program and retry.
de|Cache leeren|Inhalt des Ordners cache löschen: heruntergeladene Pakete, Client-Caches, temporäre Dateien|Den gesamten Inhalt des Ordners cache löschen? Es sind regenerierbare Caches und werden automatisch neu erstellt.|Das Programm wurde mit einem Fehler beendet (Code {0}). Zur Diagnose mit Debug starten.|Einige Dateien sind belegt — Programm schließen und erneut versuchen.
fr|Vider le cache|Supprimer le contenu du dossier cache : paquets téléchargés, caches clients, fichiers temporaires|Supprimer tout le contenu du dossier cache ? Ce sont des caches régénérables, recréés automatiquement.|Le programme s'est terminé avec une erreur (code {0}). Lancez avec débogage pour diagnostiquer.|Certains fichiers sont utilisés — fermez le programme et réessayez.
es|Vaciar caché|Eliminar el contenido de la carpeta cache: paquetes descargados, cachés de clientes, archivos temporales|¿Eliminar todo el contenido de la carpeta cache? Son cachés regenerables y se recrearán automáticamente.|El programa terminó con un error (código {0}). Inicie con depuración para diagnosticar.|Algunos archivos están en uso — cierre el programa e inténtelo de nuevo.
it|Svuota la cache|Elimina il contenuto della cartella cache: pacchetti scaricati, cache dei client, file temporanei|Eliminare tutto il contenuto della cartella cache? Sono cache rigenerabili e verranno ricreate automaticamente.|Il programma è terminato con un errore (codice {0}). Avvia con debug per diagnosticare.|Alcuni file sono in uso — chiudi il programma e riprova.
pt|Limpar cache|Apagar o conteúdo da pasta cache: pacotes descarregados, caches de clientes, ficheiros temporários|Apagar todo o conteúdo da pasta cache? São caches regeneráveis e serão recriados automaticamente.|O programa terminou com um erro (código {0}). Inicie com depuração para diagnosticar.|Alguns ficheiros estão em uso — feche o programa e tente novamente.
nl|Cache wissen|Inhoud van de map cache verwijderen: gedownloade pakketten, client-caches, tijdelijke bestanden|Alle inhoud van de map cache verwijderen? Dit zijn regenereerbare caches en worden automatisch opnieuw aangemaakt.|Het programma is beëindigd met een fout (code {0}). Start met foutopsporing voor diagnose.|Sommige bestanden zijn in gebruik — sluit het programma en probeer opnieuw.
pl|Wyczyść pamięć podręczną|Usuń zawartość folderu cache: pobrane pakiety, pamięci podręczne klientów, pliki tymczasowe|Usunąć całą zawartość folderu cache? To regenerowalne pamięci podręczne, odtworzą się automatycznie.|Program zakończył się błędem (kod {0}). Uruchom z debugowaniem, aby zdiagnozować.|Niektóre pliki są używane — zamknij program i spróbuj ponownie.
tr|Önbelleği temizle|cache klasörünün içeriğini sil: indirilen paketler, istemci önbellekleri, geçici dosyalar|cache klasörünün tüm içeriği silinsin mi? Bunlar yeniden oluşturulabilir önbelleklerdir, otomatik olarak geri gelir.|Program bir hatayla sonlandı (kod {0}). Tanı için hata ayıklama ile başlatın.|Bazı dosyalar kullanımda — programı kapatıp tekrar deneyin.
ar|مسح الذاكرة المؤقتة|حذف محتوى مجلد cache: الحزم المُنزَّلة وذاكرة العملاء المؤقتة والملفات المؤقتة|حذف كل محتوى مجلد cache؟ هذه ذاكرات مؤقتة قابلة لإعادة الإنشاء وستُعاد تلقائيًا.|انتهى البرنامج بخطأ (الرمز {0}). شغّل مع التصحيح للتشخيص.|بعض الملفات قيد الاستخدام — أغلق البرنامج وأعد المحاولة.
el|Καθαρισμός προσωρινής μνήμης|Διαγραφή περιεχομένων του φακέλου cache: ληφθέντα πακέτα, προσωρινές μνήμες πελατών, προσωρινά αρχεία|Διαγραφή όλων των περιεχομένων του φακέλου cache; Είναι αναγεννήσιμες προσωρινές μνήμες και θα δημιουργηθούν ξανά αυτόματα.|Το πρόγραμμα τερμάτισε με σφάλμα (κωδικός {0}). Εκκινήστε με εντοπισμό σφαλμάτων για διάγνωση|Ορισμένα αρχεία χρησιμοποιούνται — κλείστε το πρόγραμμα και δοκιμάστε ξανά.
bg|Изчистване на кеша|Изтриване на съдържанието на папка cache: изтеглени пакети, кешове на клиенти, временни файлове|Изтриване на цялото съдържание на папка cache? Това са регенерируеми кешове и ще бъдат създадени отново автоматично.|Програмата завърши с грешка (код {0}). Стартирайте с дебъг за диагностика.|Някои файлове са заети — затворете програмата и опитайте отново.
uk|Очистити кеш|Видалити вміст папки cache: завантажені пакети, кеші клієнтів, тимчасові файли|Видалити весь вміст папки cache? Це відновлювані кеші, вони відтворяться автоматично.|Програма завершилася з помилкою (код {0}). Для діагностики запустіть із налагодженням.|Деякі файли зайняті — закрийте програму та повторіть.
cs|Vymazat mezipaměť|Smazat obsah složky cache: stažené balíčky, mezipaměti klientů, dočasné soubory|Smazat celý obsah složky cache? Jde o regenerovatelné mezipaměti, obnoví se automaticky.|Program skončil s chybou (kód {0}). Spusťte s laděním pro diagnostiku.|Některé soubory jsou používány — zavřete program a zkuste to znovu.
sk|Vymazať vyrovnávaciu pamäť|Odstrániť obsah priečinka cache: stiahnuté balíčky, vyrovnávacie pamäte klientov, dočasné súbory|Odstrániť celý obsah priečinka cache? Ide o regenerovateľné vyrovnávacie pamäte, obnovia sa automaticky.|Program sa skončil s chybou (kód {0}). Spustite s ladením na diagnostiku.|Niektoré súbory sú používané — zavrite program a skúste to znova.
hu|Gyorsítótár törlése|A cache mappa tartalmának törlése: letöltött csomagok, kliens gyorsítótárak, ideiglenes fájlok|A cache mappa teljes tartalma törölhető? Ezek újragenerálható gyorsítótárak, automatikusan újra létrejönnek.|A program hibával fejeződött be ({0} kód). Diagnosztikához indítsa hibakereséssel.|Egyes fájlok használatban vannak — zárja be a programot, és próbálja újra.
ro|Golire cache|Șterge conținutul folderului cache: pachete descărcate, cache-uri de clienți, fișiere temporare|Ștergi tot conținutul folderului cache? Sunt cache-uri regenerabile și vor fi recreate automat.|Programul s-a încheiat cu o eroare (cod {0}). Lansați cu depanare pentru diagnostic.|Unele fișiere sunt utilizate — închideți programul și încercați din nou.
da|Ryd cachen|Slet indholdet af mappen cache: downloadede pakker, klientcaches, midlertidige filer|Slet alt indhold i mappen cache? Det er regenererbare caches og genskabes automatisk.|Programmet afsluttede med en fejl (kode {0}). Start med fejlfinding for at diagnosticere.|Nogle filer er i brug — luk programmet og prøv igen.
no|Tøm hurtigbufferen|Slett innholdet i mappen cache: nedlastede pakker, klientbuffere, midlertidige filer|Slette alt innhold i mappen cache? Dette er regenererbare buffere og opprettes automatisk på nytt.|Programmet ble avsluttet med en feil (kode {0}). Start med feilsøking for diagnostikk.|Noen filer er i bruk — lukk programmet og prøv igjen.
sv|Rensa cachen|Radera innehållet i mappen cache: nedladdade paket, klientcache, temporära filer|Radera allt innehåll i mappen cache? Det är regenererbara caches och återskapas automatiskt.|Programmet avslutades med ett fel (kod {0}). Starta med felsökning för diagnostik.|Vissa filer används — stäng programmet och försök igen.
fi|Tyhjennä välimuisti|Poista cache-kansion sisältö: ladatut paketit, asiakasvälimuistit, väliaikaiset tiedostot|Poistetaanko koko cache-kansion sisältö? Nämä ovat uudelleen luotavia välimuisteja ja luodaan automaattisesti uudelleen.|Päättyi virheeseen (koodi {0}). Käynnistä vianhakutilassa diagnostiikkaa varten.|Jotkin tiedostot ovat käytössä — sulje ohjelma ja yritä uudelleen.
et|Tühjenda vahemälu|Kustuta kausta cache sisu: allalaaditud paketid, klientide vahemälud, ajutised failid|Kustutada kogu kausta cache sisu? Need on taastootavad vahemälud ja luuakse automaatselt uuesti.|Program lõppes veaga (koodi {0}). Diagnoosimiseks käivita silumisega.|Mõned failid on kasutuses — sulge programm ja proovi uuesti.
lv|Notīrīt kešatmiņu|Dzēst mapes cache saturu: lejupielādētās paketes, klientu kešatmiņas, pagaidu failus|Dzēst visu mapes cache saturu? Tie ir atjaunojami kešatmiņas faili, kas tiks atjaunoti automātiski.|Programma beidzās ar kļūdu (kods {0}). Diagnostikai palaidiet ar atkļūdošanu.|Daži faili ir aizņemti — aizveriet programmu un mēģiniet vēlreiz.
lt|Išvalyti talpyklą|Ištrinti aplanko cache turinį: atsisiųstus paketus, klientų talpyklas, laikinus failus|Ištrinti visą aplanko cache turinį? Tai atkuriamos talpyklos, bus sukurtos iš naujo automatiškai.|Programa baigėsi klaida (kodas {0}). Diagnostikai paleiskite su derinimu.|Kai kurie failai naudojami — uždarykite programą ir bandykite dar kartą.
hi|कैश साफ़ करें|cache फ़ोल्डर की सामग्री हटाएँ: डाउनलोड किए गए पैकेज, क्लाइंट कैश, अस्थायी फ़ाइलें|cache फ़ोल्डर की सभी सामग्री हटाएँ? ये पुनर्निर्मित होने वाले कैश हैं, स्वतः फिर से बन जाएँगे।|प्रोग्राम त्रुटि के साथ समाप्त हुआ (कोड {0})। निदान के लिए डिबग के साथ चलाएँ।|कुछ फ़ाइलें उपयोग में हैं — प्रोग्राम बंद करके पुनः प्रयास करें।
th|ล้างแคช|ลบเนื้อหาของโฟลเดอร์ cache: แพ็กเกจที่ดาวน์โหลด แคชของไคลเอนต์ ไฟล์ชั่วคราว|ลบเนื้อหาทั้งหมดของโฟลเดอร์ cache หรือไม่? เหล่านี้เป็นแคชที่สร้างใหม่ได้และจะถูกสร้างขึ้นใหม่โดยอัตโนมัติ|โปรแกรมสิ้นสุดด้วยข้อผิดพลาด (รหัส {0}) เริ่มพร้อมดีบักเพื่อวินิจฉัย|ไฟล์บางไฟล์กำลังถูกใช้งาน — ปิดโปรแกรมแล้วลองอีกครั้ง
vi|Xóa bộ nhớ đệm|Xóa nội dung thư mục cache: gói đã tải, bộ nhớ đệm của khách, tệp tạm|Xóa toàn bộ nội dung thư mục cache? Đây là bộ nhớ đệm có thể tạo lại và sẽ tự động được tạo mới.|Chương trình kết thúc với lỗi (mã {0}). Khởi chạy với gỡ lỗi để chẩn đoán.|Một số tệp đang được sử dụng — đóng chương trình và thử lại.
id|Bersihkan cache|Hapus isi folder cache: paket yang diunduh, cache klien, file sementara|Hapus semua isi folder cache? Ini adalah cache yang dapat dibuat ulang dan akan dibuat ulang secara otomatis.|Program berakhir dengan error (kode {0}). Jalankan dengan debug untuk diagnosis.|Beberapa file sedang digunakan — tutup program dan coba lagi.
ms|Kosongkan cache|Padam kandungan folder cache: pakej yang dimuat turun, cache klien, fail sementara|Padam semua kandungan folder cache? Ini ialah cache yang boleh dijana semula dan akan diwujudkan semula secara automatik.|Program tamat dengan ralat (kod {0}). Lancar dengan nyahpepijat untuk diagnosis.|Sesetengah fail sedang digunakan — tutup program dan cuba lagi.
ca|Buida la memòria cau|Esborra el contingut de la carpeta cache: paquets baixats, memòries cau de clients, fitxers temporals|Esborrar tot el contingut de la carpeta cache? Són memòries cau regenerables i es recrearan automàticament.|El programa ha acabat amb un error (codi {0}). Inicia amb depuració per diagnosticar.|Alguns fitxers estan en ús — tanqueu el programa i torneu-ho a provar.
zh-CN|清除缓存|删除 cache 文件夹的内容：已下载的包、客户端缓存、临时文件|删除 cache 文件夹的全部内容？这些是可重新生成的缓存，会自动重建。|程序出错退出（代码 {0}）。请用调试模式启动以诊断。|部分文件被占用 — 请关闭程序后重试。
zh-TW|清除快取|刪除 cache 資料夾的內容：已下載的套件、用戶端快取、暫存檔|刪除 cache 資料夾的全部內容？這些是可重新產生的快取，會自動重建。|程式錯誤結束（代碼 {0}）。請用偵錯模式啟動以診斷。|部分檔案被佔用 — 請關閉程式後重試。
ja|キャッシュを消去|cache フォルダーの内容を削除: ダウンロードしたパッケージ、クライアントキャッシュ、一時ファイル|cache フォルダーの内容をすべて削除しますか? これらは再生成可能なキャッシュで、自動的に再作成されます。|プログラムはエラーで終了しました (コード {0})。診断にはデバッグで起動してください。|一部のファイルが使用中です — プログラムを閉じて再試行してください。
ko|캐시 지우기|cache 폴더의 내용 삭제: 다운로드한 패키지, 클라이언트 캐시, 임시 파일|cache 폴더의 전체 내용을 삭제할까요? 재생성 가능한 캐시이며 자동으로 다시 생성됩니다.|프로그램이 오류로 종료되었습니다 (코드 {0}). 진단하려면 디버그로 실행하세요.|일부 파일이 사용 중입니다 — 프로그램을 닫고 다시 시도하세요.
";

    static string[] Tr()
    {
        Dictionary<string, string[]> map = new Dictionary<string, string[]>(StringComparer.OrdinalIgnoreCase);
        List<string> order = new List<string>();
        foreach (string row in RES.Split('\n'))
        {
            string line = row.Trim();
            if (line.Length == 0) continue;
            string[] parts = line.Split('|');
            if (parts.Length >= 22 && !map.ContainsKey(parts[0]))
            {
                map[parts[0]] = parts;
                order.Add(parts[0]);
            }
        }
        foreach (string row in RES2.Split('\n'))
        {
            string line = row.Trim();
            if (line.Length == 0) continue;
            string[] parts = line.Split('|');
            if (parts.Length >= 4 && map.ContainsKey(parts[0]))
            {
                string[] merged = new string[27];
                map[parts[0]].CopyTo(merged, 0);
                for (int i = 1; i < parts.Length && i < 6; i++) merged[21 + i] = parts[i];
                map[parts[0]] = merged;
            }
        }
        List<string> keys = new List<string>(map.Keys);
        foreach (string key in keys)
        {
            string[] row = map[key];
            if (row.Length < 27)
            {
                string[] padded = new string[27];
                row.CopyTo(padded, 0);
                map[key] = padded;
            }
        }
        string name = CultureInfo.CurrentUICulture.Name;
        string[] s;
        if (map.TryGetValue(name, out s)) return s;
        string baseName = name.Split('-')[0];
        foreach (string key in order)
        {
            if (key.Split('-')[0] == baseName) return map[key];
        }
        return map["en"];
    }

    // Localized (ru/en) wording for the portable-state UI. Errors shown to
    // users stay friendly; technical issue codes appear only under Details.
    // Public state labels are human wording; the internal machine state
    // "hybrid" (a prepared Ready state) is never shown to users.
    static string StateText(string key)
    {
        bool ru = CultureInfo.CurrentUICulture.Name.StartsWith("ru", StringComparison.OrdinalIgnoreCase);
        switch (key)
        {
            case "storage": return ru ? "Хранение" : "Storage";
            case "current": return ru ? "Текущее состояние: " : "Current state: ";
            case "checking": return ru ? "Проверка…" : "Checking…";
            case "section_state": return ru ? "Состояние установки" : "Installation state";
            case "tip_section_state": return ru
                ? "Открыть выбор состояния установки: компактная или полная"
                : "Open the installation state choices: compact or full";
            case "state_development": return ru ? "Среда разработки" : "Development environment";
            case "state_ready": return ru ? "Публикация" : "Publication";
            case "state_compact_ready": return ru ? "Подготовленная публикация" : "Prepared publication";
            case "state_full": return ru ? "Полная установка" : "Full installation";
            case "state_ordinary": return ru ? "Обычная портативная папка" : "Ordinary portable folder";
            case "needs_attention": return ru ? "Некоторые файлы программы требуют внимания" : "Some program files need attention";
            case "unavailable": return ru ? "Сведения о хранении недоступны" : "Storage information is unavailable";
            case "choice_development": return ru ? "Среда разработки" : "Development environment";
            case "choice_compact": return ru ? "Подготовить публикацию" : "Prepare publication";
            case "choice_compact_cache": return ru ? "Компактная установка (подготовить кэш) (в разработке)" : "Compact installation (prepare cache) (in development)";
            case "choice_full": return ru ? "Полная установка" : "Full installation";
            case "apply": return ru ? "Применить" : "Apply";
            case "install_body": return ru
                ? "Выберите, как хранить эту копию. Ничего не изменится, пока вы не нажмёте «Применить»."
                : "Choose how this copy is stored. Nothing changes until you press Apply.";
            case "ready_title": return ru ? "Требуется подготовка" : "Preparation needed";
            case "ready_body": return ru
                ? "Эта копия хранится в компактном виде. Выберите, как её подготовить; ничего не будет изменено, пока вы не нажмёте «Продолжить»."
                : "This copy is stored in compact form. Choose how to prepare it; nothing is changed until you press Continue.";
            case "ready_note": return ru ? "Готово к запуску." : "Ready to launch.";
            case "continue": return ru ? "Продолжить" : "Continue";
            case "restore_cache": return ru ? "Восстановить кэш программы" : "Restore program cache";
            case "tip_restore_cache": return ru ? "Пересоздать подготовленный кэш программы из компактной копии" : "Rebuild the prepared program cache from the compact copy";
            case "restore_progress": return ru ? "Восстановление кэша программы…" : "Restoring the program cache…";
            case "preparing": return ru ? "Подготовка PuriPuly Heart…" : "Preparing PuriPuly Heart…";
            case "preparing_detail": return ru ? "Это может занять несколько минут. Настройки и модели не изменятся." : "This may take a few minutes. Your settings and models will not be changed.";
            case "transitioning": return ru ? "Изменение состояния…" : "Changing state…";
            case "remove_copy_title": return ru ? "Удалить компактную копию?" : "Remove compact copy?";
            case "remove_copy_body": return ru ? "Файлы программы готовы к работе. Удалить компактную копию? Её можно создать снова позже. Настройки и модели не изменятся." : "The program files are ready to use. Remove the compact copy? You can create it again later. Your settings and models will not be changed.";
            case "compact_only_title": return ru ? "Оставить только компактную копию?" : "Keep only the compact copy?";
            case "compact_only_body": return ru ? "Файлы программы будут подготовлены заново при следующем запуске. Настройки и модели сохранятся. Перед продолжением закройте PuriPuly Heart." : "Program files will be prepared again on the next launch. Your settings and models will stay. Close PuriPuly Heart before continuing.";
            case "transition_done_note": return ru ? "Состояние изменено." : "The state was changed.";
            case "gate_required": return ru ? "Изменение состояния отключено: это не изолированная тестовая копия." : "State changes are disabled: this is not an isolated test copy.";
            case "confirm_required": return ru ? "Требуется подтверждение: повторите команду с --yes." : "Confirmation required: repeat the command with --yes.";
            case "unsupported_transition": return ru ? "Этот переход состояния недоступен." : "This state transition is not available.";
            case "transition_failed": return ru ? "Не удалось изменить состояние. Попробуйте ещё раз." : "Could not change the state. Please try again.";
            case "prepare_failed": return ru ? "Не удалось подготовить файлы программы." : "Could not prepare the program files.";
            case "repair_failed": return ru ? "Не удалось восстановить кэш программы." : "Could not restore the program cache.";
            case "cannot_start": return ru ? "Запуск невозможен: файлы программы отсутствуют или повреждены." : "Cannot start: program files are missing or damaged.";
            case "cache_unavailable": return ru ? "Подготовленный кэш программы недоступен." : "The prepared program cache is unavailable.";
            case "details": return ru ? "Подробности" : "Details";
            case "retry": return ru ? "Повторить" : "Retry";
            case "recover_now": return ru ? "Восстановить состояние" : "Recover state";
            case "tip_recover_now": return ru
                ? "Безопасно завершить или откатить прерванную операцию. Настройки и модели не изменятся."
                : "Safely complete or roll back the interrupted operation. Your settings and models will not change.";
            case "recovery_warning": return ru
                ? "Предыдущее изменение было прервано. Данные в безопасности; нажмите «Восстановить состояние»."
                : "A previous operation was interrupted. Your data is safe; press Recover state.";
            case "recovering": return ru ? "Восстановление состояния…" : "Recovering state…";
            case "recover_failed": return ru
                ? "Не удалось восстановить состояние. Попробуйте ещё раз."
                : "Could not recover the state. Please try again.";
            case "recover_confirm_title": return ru ? "Завершить восстановление?" : "Complete the recovery?";
            case "recover_confirm_body": return ru
                ? "Восстановление завершит подготовку полной установки и удалит оставшиеся файлы компактной копии. Настройки и модели не изменятся."
                : "The recovery will finish preparing the full installation and delete the remaining compact-copy files. Your settings and models will not be changed.";
            case "recovery_required_note": return ru
                ? "Требуется восстановление после прерванной операции."
                : "Recovery is required after an interrupted operation.";
            case "backend_missing": return ru
                ? "Требуемый компонент распознавания речи ({0}) не подготовлен."
                : "The required speech component ({0}) is not prepared.";
            case "prepare_backend": return ru ? "Подготовить ASR ({0})" : "Prepare ASR ({0})";
            case "prepare_backend_generic": return ru ? "Подготовить ASR" : "Prepare ASR";
            case "tip_prepare_backend": return ru
                ? "Подготовить файлы компонента распознавания ({0}) из компактной копии. Выполняется один раз, без фоновой загрузки."
                : "Prepare the speech component files ({0}) from the compact copy. Runs once, never in the background.";
            case "tip_prepare_backend_generic": return ru
                ? "Подготовить файлы компонента распознавания из компактной копии. Выполняется один раз, без фоновой загрузки."
                : "Prepare the speech component files from the compact copy. Runs once, never in the background.";
            case "preparing_backend": return ru ? "Подготовка ASR ({0})…" : "Preparing ASR ({0})…";
            case "backend_prepare_failed": return ru
                ? "Не удалось подготовить компонент распознавания. Попробуйте ещё раз."
                : "Could not prepare the speech component. Please try again.";
            case "backend_cpu": return "CPU";
            case "backend_vulkan": return "Vulkan";
            case "backend_cuda": return "CUDA";
            case "error_title": return ru ? "PuriPuly Heart — проблема" : "PuriPuly Heart — problem";
            case "log_caption": return ru ? "Журнал: " : "Log: ";
            case "open_log_folder": return ru ? "Открыть папку с логами" : "Open log folder";
        }
        return key;
    }

    // Neutral short names for the current-state display. The public user
    // modes are Development environment / Full installation; the technical
    // packed Ready state is presented as Publication, and the internal
    // prepared-cache machine state as Prepared publication, in user-facing
    // text.
    static string ShortState(string state)
    {
        switch ((state ?? "").ToLowerInvariant())
        {
            case "development": return StateText("state_development");
            case "ready": return StateText("state_ready");
            case "hybrid": return StateText("state_compact_ready");
            case "unpacked": return StateText("state_full");
            case "ordinary": return StateText("state_ordinary");
            default: return StateText("needs_attention");
        }
    }

    static bool FixtureGateEnabled()
    {
        return string.Equals(Environment.GetEnvironmentVariable(FixtureGateOptIn), "1", StringComparison.Ordinal);
    }

    static bool DevelopmentToolOptIn()
    {
        return string.Equals(Environment.GetEnvironmentVariable(DevelopmentStateOptIn), "1", StringComparison.Ordinal)
            || FixtureGateEnabled();
    }

    enum StateToolMode { Unavailable, Production, Fixture }

    // Read-only state queries: the production runtime tool when present, else the
    // development build behind its explicit read-only opt-in.
    static bool FindNativeTool(string root, out string path)
    {
        path = Path.Combine(root, "tools", "portable_runtime.exe");
        if (File.Exists(path)) return true;

        // Development-only standard-layout adapter. Production installations never
        // use this generated tool implicitly, and no mutation/fixture flags are forwarded.
        path = Path.Combine(root, "var", "cache", "portable_lzham", "build", "portable_archive.exe");
        if (DevelopmentToolOptIn() && File.Exists(path)) return true;
        path = null;
        return false;
    }

    // Mutations: ordinary production installations use tools/portable_runtime.exe
    // with --production, no environment variables, and never receive --fixture.
    // Isolated test fixtures keep using the development build, but only behind the
    // explicit PURIPULY_PORTABLE_FIXTURE gate, and only it ever receives --fixture.
    static StateToolMode ResolveStateTool(string root, out string path)
    {
        path = Path.Combine(root, "tools", "portable_runtime.exe");
        if (File.Exists(path)) return StateToolMode.Production;
        path = Path.Combine(root, "var", "cache", "portable_lzham", "build", "portable_archive.exe");
        if (FixtureGateEnabled() && File.Exists(path)) return StateToolMode.Fixture;
        path = null;
        return StateToolMode.Unavailable;
    }

    class NativeResult
    {
        public bool Available;
        public int ExitCode;
        public string StdOut = "";
        public string StdErr = "";
    }

    // ---------------- Diagnostic log ----------------
    //
    // Shared per-install JSONL diagnostic log at
    // <root>/var/data_user/logs/portable.log, appended by both the launcher and
    // the native state tool. Records carry a schema, UTC timestamps, and an
    // operation_id linking all records of one launch/transition/repair; the id
    // is passed to the native tool through the PURIPULY_OPERATION_ID environment
    // variable. Writers interlock appends and rotation through a named mutex.
    // Never log secrets, environment blocks, or user settings. Logging must stay
    // nonfatal: read-only media or a locked file never fails the app.
    //
    // Read-only commands (status/check/verify, launch-command, log-path) must
    // perform ZERO log file I/O — not even on failure — so they keep working on
    // read-only media. File logging happens only inside actual launch,
    // transition, prepare, repair, and finalize operation contexts.

    const string LogSchema = "pplstate-log-v1";
    const string LogFileName = "portable.log";
    const string LogArchiveFileName1 = "portable.log.1";
    const string LogArchiveFileName2 = "portable.log.2";
    const string OperationIdEnv = "PURIPULY_OPERATION_ID";
    const long LogMaxBytes = 512L * 1024;
    const int LogMaxStreamChars = 4000;
    static readonly object LogSync = new object();
    static bool logUnavailable;
    static string currentOperationId;
    static bool currentLogging;
    static string pendingLauncherStart = "";
    static bool launcherStartWritten;

    static string LogDirectory(string root)
    {
        return Path.Combine(root, "var", "data_user", "logs");
    }

    static string LogPath(string root)
    {
        return Path.Combine(LogDirectory(root), LogFileName);
    }

    // Local\PPLPAK02-Log-<sha256(uppercase-canonical-UTF8-log-path)>, identical
    // on the native side, so appends and rotation interlock across processes.
    // The launcher root is the exe directory (already canonical in practice);
    // GetFullPath + uppercase keeps ordinary full paths aligned with native.
    static string LogMutexName(string path)
    {
        string canonical = Path.GetFullPath(path).ToUpperInvariant();
        byte[] bytes = System.Text.Encoding.UTF8.GetBytes(canonical);
        byte[] hash = System.Security.Cryptography.SHA256.Create().ComputeHash(bytes);
        System.Text.StringBuilder builder = new System.Text.StringBuilder("Local\\PPLPAK02-Log-");
        foreach (byte b in hash) builder.Append(b.ToString("x2", CultureInfo.InvariantCulture));
        return builder.ToString();
    }

    static string NewOperationId()
    {
        return Guid.NewGuid().ToString("N");
    }

    // The GUI single-instance mutex is scoped to the installation root (same
    // root still allows only one launcher; different portable copies can run
    // concurrently instead of silently exiting). CLI invocations return before
    // the GUI section and never take it, so headless use is unaffected.
    static string LauncherMutexName(string root)
    {
        string canonical = Path.GetFullPath(root).ToUpperInvariant();
        byte[] bytes = System.Text.Encoding.UTF8.GetBytes(canonical);
        byte[] hash = System.Security.Cryptography.SHA256.Create().ComputeHash(bytes);
        System.Text.StringBuilder builder = new System.Text.StringBuilder("Local\\PuriPuly-Heart-Portable-Launcher-");
        foreach (byte b in hash) builder.Append(b.ToString("x2", CultureInfo.InvariantCulture));
        return builder.ToString();
    }

    static string Trunc(string value)
    {
        if (value == null) return "";
        if (value.Length <= LogMaxStreamChars) return value;
        return value.Substring(0, LogMaxStreamChars) + "...<truncated>";
    }

    // Bounded rotation: portable.log -> portable.log.1 -> portable.log.2.
    // Caller holds the writer mutex.
    static void RotateLogIfNeeded(string path)
    {
        try
        {
            FileInfo info = new FileInfo(path);
            if (!info.Exists || info.Length <= LogMaxBytes) return;
            string dir = info.DirectoryName;
            string first = Path.Combine(dir, LogArchiveFileName1);
            string second = Path.Combine(dir, LogArchiveFileName2);
            if (File.Exists(second)) File.Delete(second);
            if (File.Exists(first)) File.Move(first, second);
            File.Move(path, first);
        }
        catch
        {
            // Rotation is best effort; a racing writer or locked file must not
            // break logging or the operation in progress.
        }
    }

    static void LogEvent(string root, string level, string operationId, string eventName,
        string message, Dictionary<string, object> data)
    {
        if (logUnavailable) return;
        Mutex mutex = null;
        bool owned = false;
        try
        {
            string dir = LogDirectory(root);
            string path = Path.Combine(dir, LogFileName);
            Dictionary<string, object> record = new Dictionary<string, object>();
            record["ts"] = DateTime.UtcNow.ToString("yyyy-MM-dd'T'HH:mm:ss.fffZ", CultureInfo.InvariantCulture);
            record["schema"] = LogSchema;
            record["level"] = level;
            record["event"] = eventName;
            record["operation_id"] = operationId ?? "";
            record["message"] = message ?? "";
            if (data != null && data.Count > 0) record["data"] = data;
            string line = new JavaScriptSerializer().Serialize(record);
            byte[] bytes = new System.Text.UTF8Encoding(false).GetBytes(line + "\n");
            mutex = new Mutex(false, LogMutexName(path));
            owned = mutex.WaitOne(TimeSpan.FromSeconds(5));
            if (!owned) return;
            lock (LogSync)
            {
                Directory.CreateDirectory(dir);
                RotateLogIfNeeded(path);
                using (FileStream stream = new FileStream(path, FileMode.Append, FileAccess.Write, FileShare.ReadWrite))
                {
                    stream.Write(bytes, 0, bytes.Length);
                    stream.Flush();
                }
            }
        }
        catch
        {
            // Logging is diagnostic only: read-only media, a blocking file, or
            // a permissions problem must never fail the launcher.
            logUnavailable = true;
        }
        finally
        {
            try { if (owned && mutex != null) mutex.ReleaseMutex(); }
            catch { }
            try { if (mutex != null) mutex.Dispose(); }
            catch { }
        }
    }

    // Opens one operation context (launch/transition/prepare/repair). All
    // native calls and events until EndOperation share its operation_id, which
    // is also passed to the native tool for correlated logging. Only these
    // contexts enable file logging; routine read-only probes run silent.
    static string BeginOperation(string root, string kind, Dictionary<string, object> fields)
    {
        string id = NewOperationId();
        currentOperationId = id;
        currentLogging = true;
        WriteLauncherStartOnce(root);
        LogEvent(root, "info", id, "operation_begin", kind, fields);
        return id;
    }

    // The launcher_start record is written lazily with the first logged
    // operation, so merely opening the GUI or running read-only commands on
    // read-only media performs no log file I/O at all.
    static void WriteLauncherStartOnce(string root)
    {
        if (launcherStartWritten) return;
        launcherStartWritten = true;
        Dictionary<string, object> startData = new Dictionary<string, object>();
        startData["launcher_version"] = LauncherVersion;
        startData["source"] = pendingLauncherStart;
        LogEvent(root, "info", null, "launcher_start", pendingLauncherStart, startData);
    }

    static void EndOperation(string root, string id, bool success, string note)
    {
        Dictionary<string, object> data = new Dictionary<string, object>();
        data["success"] = success;
        LogEvent(root, success ? "info" : "error", id, "operation_result", note ?? (success ? "ok" : "failed"), data);
        if (currentOperationId == id)
        {
            currentOperationId = null;
            currentLogging = false;
        }
    }

    static void LogException(string root, string operationId, Exception ex)
    {
        Dictionary<string, object> data = new Dictionary<string, object>();
        data["type"] = ex.GetType().Name;
        LogEvent(root, "error", operationId, "exception", Trunc(ex.Message), data);
    }

    // ---------------- Launcher state flags ----------------
    //
    // var/state/launcher.json (schema pplstate-launcher-state-v1) is a small
    // launcher-owned accelerator for GUI decisions. It never replaces the
    // native tool's physical verification: it is written only from a fresh
    // cheap native status read after a successful transition, it is consumed
    // only by the GUI startup and Launch paths, and a first-run Ready flag
    // is honored only while the native tool still reports first_run; any
    // disagreement invalidates the flag. Public hints are only
    // development|ready|unpacked|ordinary. Transitions and explicit checks
    // always query the native tool. The native state tool never reads or
    // writes this file.

    const string LauncherStateSchema = "pplstate-launcher-state-v1";
    const string LauncherStateFileName = "launcher.json";

    class LauncherFlags
    {
        public string StateHint = "";
        public bool FirstRunReady;
        public bool PreparedCache;
        public bool RecoveryPending;
        // Launcher-sighted backend request: the app/runtime reported this
        // feature missing (ASR_BACKEND_MISSING); the Maintenance Prepare
        // action appears for it and clears after successful preparation.
        public string RequestedBackend = "";
    }

    static string LauncherStatePath(string root)
    {
        return Path.Combine(root, "var", "state", LauncherStateFileName);
    }

    // Map native status truth to launcher flags. Public hints are only
    // development|ready|unpacked|ordinary: a legacy raw-Hybrid folder is
    // reported by the native tool as Ready already, and an old tool that
    // still says "hybrid" is tolerated by mapping it to Ready here. The
    // first-run claim is kept only for an unprepared Ready state.
    static LauncherFlags FlagsFromStatus(StatusInfo status)
    {
        if (status == null || (status.SelectedMode == null && status.Observed == null)) return null;
        string mode = status.SelectedMode ?? status.Observed;
        if (mode == "hybrid") mode = "ready";
        LauncherFlags flags = new LauncherFlags();
        flags.StateHint = mode;
        flags.PreparedCache = status.PreparedCache ?? false;
        flags.FirstRunReady = mode == "ready"
            && (status.FirstRun ?? !flags.PreparedCache);
        flags.RecoveryPending = StatusRecoveryPending(status);
        return flags;
    }

    static LauncherFlags ReadLauncherFlags(string root)
    {
        try
        {
            string path = LauncherStatePath(root);
            if (!File.Exists(path)) return null;
            Dictionary<string, object> document = new JavaScriptSerializer().DeserializeObject(
                File.ReadAllText(path)) as Dictionary<string, object>;
            if (document == null || JsonString(document, "schema") != LauncherStateSchema) return null;
            LauncherFlags flags = new LauncherFlags();
            flags.StateHint = JsonString(document, "state_hint") ?? "";
            flags.FirstRunReady = JsonBool(document, "first_run_ready") ?? false;
            flags.PreparedCache = JsonBool(document, "prepared_cache") ?? false;
            flags.RecoveryPending = JsonBool(document, "recovery_pending") ?? false;
            flags.RequestedBackend = JsonString(document, "requested_backend") ?? "";
            return flags;
        }
        catch { return null; }
    }

    static void WriteLauncherFlags(string root, LauncherFlags flags)
    {
        // Best effort and deliberately nonfatal: the flags only accelerate
        // GUI decisions, so a read-only or locked var/state must never fail
        // the operation that produced them.
        try
        {
            string path = LauncherStatePath(root);
            Directory.CreateDirectory(Path.GetDirectoryName(path));
            Dictionary<string, object> document = new Dictionary<string, object>();
            document["schema"] = LauncherStateSchema;
            document["state_hint"] = flags.StateHint ?? "";
            document["first_run_ready"] = flags.FirstRunReady;
            document["prepared_cache"] = flags.PreparedCache;
            document["recovery_pending"] = flags.RecoveryPending;
            document["requested_backend"] = flags.RequestedBackend ?? "";
            string line = new JavaScriptSerializer().Serialize(document);
            string staging = path + ".tmp-" + Guid.NewGuid().ToString("N");
            File.WriteAllText(staging, line + "\n", new System.Text.UTF8Encoding(false));
            try { if (File.Exists(path)) File.Delete(path); } catch { }
            File.Move(staging, path);
        }
        catch { }
    }

    // Record flags after a successful native transition. The values always
    // come from a fresh cheap native status read: the native tool is
    // authoritative for first_run/prepared_cache (a reused retained cache
    // after Development→Ready is not a first run), and the launcher file
    // only accelerates GUI decisions. Falls back to the known target only
    // when the status read itself is unavailable.
    static LauncherFlags NoteTransitionResult(string root, string fallbackTarget)
    {
        // A launcher-sighted backend request survives status-driven flag
        // rewrites; it is cleared only by a successful preparation.
        LauncherFlags previous = ReadLauncherFlags(root);
        LauncherFlags flags = null;
        NativeResult probe = RunNativeStatus(root, false);
        if (probe.StdOut.Length > 0) flags = FlagsFromStatus(ReadStatusInfo(probe.StdOut));
        if (flags == null)
        {
            string mode = fallbackTarget == "hybrid" ? "ready" : (fallbackTarget ?? "");
            flags = new LauncherFlags();
            flags.StateHint = mode;
            flags.FirstRunReady = mode == "ready";
        }
        if (previous != null && previous.RequestedBackend.Length > 0)
            flags.RequestedBackend = previous.RequestedBackend;
        WriteLauncherFlags(root, flags);
        return flags;
    }

    // Record the result of an explicit backend preparation: refresh the flags
    // from native status and clear the launcher-sighted request on success.
    static LauncherFlags NoteBackendResult(string root, string feature, bool success)
    {
        LauncherFlags flags = null;
        NativeResult probe = RunNativeStatus(root, false);
        if (probe.StdOut.Length > 0) flags = FlagsFromStatus(ReadStatusInfo(probe.StdOut));
        if (flags == null) flags = ReadLauncherFlags(root) ?? new LauncherFlags();
        if (success) flags.RequestedBackend = "";
        else if (flags.RequestedBackend.Length == 0) flags.RequestedBackend = feature;
        WriteLauncherFlags(root, flags);
        return flags;
    }

    // --production / --fixture is appended here and only here, based on the
    // resolved tool; the production tool never receives --fixture.
    static NativeResult RunNative(string root, string arguments, bool mutation)
    {
        NativeResult result = new NativeResult();
        string path;
        string modeFlag = null;
        if (mutation)
        {
            StateToolMode mode = ResolveStateTool(root, out path);
            if (mode == StateToolMode.Unavailable) return result;
            modeFlag = mode == StateToolMode.Production ? "--production" : "--fixture";
        }
        else
        {
            if (!FindNativeTool(root, out path)) return result;
        }
        result.Available = true;
        if (modeFlag != null)
        {
            // Keep the documented order "... <target> --fixture|--production [--yes]":
            // the mode flag precedes a trailing --yes.
            if (arguments.EndsWith(" --yes", StringComparison.Ordinal))
                arguments = arguments.Substring(0, arguments.Length - " --yes".Length)
                    + " " + modeFlag + " --yes";
            else
                arguments += " " + modeFlag;
        }
        // Correlate this invocation with the native tool's own log records:
        // the operation id travels in the child's environment, never in argv.
        // Invoke/result records are written only inside a logging operation
        // context; routine read-only probes stay completely log-free.
        string operationId = currentOperationId ?? NewOperationId();
        bool logging = currentLogging;
        if (logging)
        {
            Dictionary<string, object> invokeData = new Dictionary<string, object>();
            invokeData["tool"] = mutation ? "state-tool" : "state-tool-readonly";
            invokeData["arguments"] = Trunc(arguments);
            LogEvent(root, "info", operationId, "native_invoke", path, invokeData);
        }
        ProcessStartInfo psi = new ProcessStartInfo();
        psi.FileName = path;
        psi.WorkingDirectory = root;
        psi.UseShellExecute = false;
        psi.CreateNoWindow = true;
        psi.RedirectStandardOutput = true;
        psi.RedirectStandardError = true;
        psi.Arguments = arguments;
        try
        {
            psi.EnvironmentVariables[OperationIdEnv] = operationId;
        }
        catch
        {
            // Environment override is best effort; correlation degrades, the
            // operation itself is unaffected.
        }
        try
        {
            using (Process process = Process.Start(psi))
            {
                var stdout = process.StandardOutput.ReadToEndAsync();
                var stderr = process.StandardError.ReadToEndAsync();
                process.WaitForExit();
                result.StdOut = stdout.Result;
                result.StdErr = stderr.Result;
                result.ExitCode = process.ExitCode;
            }
        }
        catch (Exception ex)
        {
            result.ExitCode = 2;
            result.StdErr = ex.Message;
            if (logging) LogException(root, operationId, ex);
        }
        if (logging)
        {
            Dictionary<string, object> resultData = new Dictionary<string, object>();
            resultData["exit_code"] = result.ExitCode;
            resultData["stdout"] = Trunc(result.StdOut);
            resultData["stderr"] = Trunc(result.StdErr);
            LogEvent(root, result.ExitCode == 0 ? "info" : "error", operationId, "native_result",
                "exit_code=" + result.ExitCode, resultData);
        }
        return result;
    }

    // Mutation entry points. The mode flag is appended by RunNative only.
    static NativeResult RunNativeTransition(string root, string target, bool yes)
    {
        return RunNative(root, "transition-standard \"" + root + "\" " + target + (yes ? " --yes" : ""), true);
    }

    static NativeResult RunNativeFinalize(string root)
    {
        return RunNative(root, "finalize-standard \"" + root + "\" --delete-packs --yes", true);
    }

    static NativeResult RunNativeStatus(string root, bool verify)
    {
        return RunNative(root, (verify ? "verify-standard \"" : "status-standard \"") + root + "\" --json", false);
    }

    // Journaled recovery after an interrupted transition (rollback or safe
    // completion), per the pplstate-recovery-v1 contract. Volume-deleting
    // completions require --yes from the caller. The native JSON document is
    // always requested so both CLI and GUI can consume the result.
    static NativeResult RunNativeRecover(string root, bool yes)
    {
        return RunNative(root, "recover-standard \"" + root + "\" --json" + (yes ? " --yes" : ""), true);
    }

    // Additive fixed-feature backend materialization for the lazy packed
    // state (asr-cpu/asr-vulkan/asr-cuda), per the pplstate-backend-v1 contract.
    // Never destructive, so it never takes --yes; the native tool stages,
    // verifies, and publishes a generation-bound marker under its writer lock.
    const string BackendFeatureCpu = "asr-cpu";
    const string BackendFeatureVulkan = "asr-vulkan";
    const string BackendFeatureCuda = "asr-cuda";

    static bool KnownBackendFeature(string feature)
    {
        return feature == BackendFeatureCpu || feature == BackendFeatureVulkan || feature == BackendFeatureCuda;
    }

    static string BackendDisplay(string feature)
    {
        switch (feature)
        {
            case BackendFeatureVulkan: return StateText("backend_vulkan");
            case BackendFeatureCuda: return StateText("backend_cuda");
            default: return StateText("backend_cpu");
        }
    }

    static NativeResult RunNativeEnsureBackend(string root, string feature)
    {
        return RunNative(root, "ensure-backend-standard \"" + root + "\" " + feature + " --json", true);
    }

    // The enforced standard-v1 transition graph: Development->Ready/Unpacked;
    // Ready->Ready(prepare)/Development/Unpacked; a legacy raw-Hybrid folder
    // (reported as Ready with legacy_selected_mode) accepts only the Ready
    // self-prepare/repair; Full installation has none. "hybrid" is not a
    // public standard-v1 target anymore.
    static bool TransitionAllowed(string selected, bool legacyHybrid, string target)
    {
        switch ((selected ?? "").ToLowerInvariant())
        {
            case "development":
                return target == "ready" || target == "unpacked";
            case "ready":
                if (legacyHybrid) return target == "ready";
                return target == "ready" || target == "unpacked" || target == "development";
            default:
                return false;
        }
    }

    static bool TargetNeedsConfirmation(string selected, string target)
    {
        // Deleting packs (Full installation) always confirms; retiring the
        // payload (Development→Ready) confirms as well. The Ready self-target
        // (packed cache prepare/repair) is non-destructive and needs none.
        if (target == "unpacked") return true;
        return target == "ready" && (selected ?? "") == "development";
    }

    static string JsonString(Dictionary<string, object> document, string key)
    {
        object value;
        return document != null && document.TryGetValue(key, out value) && value != null
            ? value as string : null;
    }

    class StatusInfo
    {
        public string Observed;
        public string SelectedMode;
        public string GenerationId;
        public string OperationState;
        public bool? CanLaunch;
        public bool? FirstRun;
        public bool? PreparedCache;
        public bool? RecoveryRequired;
        public string RecoveryAction;
        public string LegacySelectedMode;
        public string CacheMode;
        public Dictionary<string, object> LazyCacheHealth;
        public Dictionary<string, Dictionary<string, object>> Backends;
        public List<string> IssueCodes = new List<string>();
        public Dictionary<string, object> PackHealth;
    }

    // recovery.required drives the launcher's recovery UX; TRANSITION_INTERRUPTED
    // is the fallback signal for tools that do not expose the recovery block.
    static bool StatusRecoveryPending(StatusInfo status)
    {
        if (status == null) return false;
        if (status.RecoveryRequired == true) return true;
        return status.IssueCodes.Contains("TRANSITION_INTERRUPTED");
    }

    static bool? JsonBool(Dictionary<string, object> document, string key)
    {
        object value;
        if (document != null && document.TryGetValue(key, out value) && value is bool)
            return (bool)value;
        return null;
    }

    static StatusInfo ReadStatusInfo(string json)
    {
        try
        {
            Dictionary<string, object> document = new JavaScriptSerializer().DeserializeObject(json) as Dictionary<string, object>;
            if (document == null) return null;
            StatusInfo info = new StatusInfo();
            info.Observed = JsonString(document, "observed_state");
            info.SelectedMode = JsonString(document, "selected_mode");
            info.GenerationId = JsonString(document, "generation_id");
            info.LegacySelectedMode = JsonString(document, "legacy_selected_mode");
            info.CanLaunch = JsonBool(document, "can_launch");
            info.FirstRun = JsonBool(document, "first_run");
            info.PreparedCache = JsonBool(document, "prepared_cache");
            object canLaunch;
            if (document.TryGetValue("can_launch", out canLaunch) && canLaunch is bool)
                info.CanLaunch = (bool)canLaunch;
            object codes;
            if (document.TryGetValue("issue_codes", out codes) && codes is object[])
            {
                foreach (object code in (object[])codes)
                {
                    string s = code as string;
                    if (s != null) info.IssueCodes.Add(s);
                }
            }
            object health;
            if (document.TryGetValue("pack_health", out health) && health is Dictionary<string, object>)
                info.PackHealth = (Dictionary<string, object>)health;
            object operation;
            if (document.TryGetValue("operation", out operation) && operation is Dictionary<string, object>)
                info.OperationState = JsonString((Dictionary<string, object>)operation, "state");
            object recovery;
            if (document.TryGetValue("recovery", out recovery) && recovery is Dictionary<string, object>)
            {
                info.RecoveryRequired = JsonBool((Dictionary<string, object>)recovery, "required");
                info.RecoveryAction = JsonString((Dictionary<string, object>)recovery, "action");
            }
            object backends;
            if (document.TryGetValue("backends", out backends) && backends is Dictionary<string, object>)
            {
                info.Backends = new Dictionary<string, Dictionary<string, object>>(StringComparer.Ordinal);
                foreach (KeyValuePair<string, object> pair in (Dictionary<string, object>)backends)
                {
                    Dictionary<string, object> entry = pair.Value as Dictionary<string, object>;
                    if (entry != null) info.Backends[pair.Key] = entry;
                }
            }
            info.CacheMode = JsonString(document, "cache_mode");
            object lazyHealth;
            if (document.TryGetValue("lazy_cache_health", out lazyHealth) && lazyHealth is Dictionary<string, object>)
                info.LazyCacheHealth = (Dictionary<string, object>)lazyHealth;
            return info;
        }
        catch { return null; }
    }

    static bool PackHealthAllAbsent(Dictionary<string, object> health)
    {
        if (health == null || health.Count == 0) return false;
        foreach (object value in health.Values)
        {
            if (value as string != "absent") return false;
        }
        return true;
    }

    static string JsonStringArray(List<string> values)
    {
        System.Text.StringBuilder builder = new System.Text.StringBuilder();
        builder.Append('[');
        for (int i = 0; i < values.Count; i++)
        {
            if (i > 0) builder.Append(',');
            builder.Append('"').Append(values[i]).Append('"');
        }
        builder.Append(']');
        return builder.ToString();
    }

    // Decides whether an explicit prepare may run before the application is
    // able to start: "prepare" for an unprepared Ready state (the
    // Ready self-target). See PlanPreparation below.
    class LaunchCommand
    {
        public string Python;
        public string Arguments;
        public string WorkingDirectory;
    }

    // Agent-4 cached-source bootstrap contract (native/windows_host/cached_source_bootstrap.py):
    //   <payload>/runtime/python/python.exe -I <payload>/runtime/python/cached_source_bootstrap.py
    //     --portable-root <start.exe root> --cache-payload-root <payload> [--import-only] -- <app argv>
    // The bootstrap anchors user data to <root>/var/data_user; sources stay packed.
    // Both cached_source_bootstrap.py and portable_bootstrap.py ship in runtime/python.
    const string CachedBootstrapFileName = "cached_source_bootstrap.py";
    const string PortableBootstrapFileName = "portable_bootstrap.py";

    static LaunchCommand BuildCachedLaunch(string root, string payload, bool debug, bool importOnly)
    {
        string pythonDir = Path.Combine(payload, "runtime", "python");
        string python = Path.Combine(pythonDir, debug ? "python.exe" : "pythonw.exe");
        if (!debug && !File.Exists(python)) python = Path.Combine(pythonDir, "python.exe");
        if (!File.Exists(python)) return null;
        if (!File.Exists(Path.Combine(pythonDir, CachedBootstrapFileName))) return null;
        if (!File.Exists(Path.Combine(pythonDir, PortableBootstrapFileName))) return null;
        LaunchCommand command = new LaunchCommand();
        command.Python = python;
        command.WorkingDirectory = root;
        command.Arguments = "-I \"" + Path.Combine(pythonDir, CachedBootstrapFileName) + "\""
            + " --portable-root \"" + root + "\""
            + " --cache-payload-root \"" + payload + "\""
            + (importOnly ? " --import-only" : "")
            + " --" + (debug ? " --debug-ui-preview" : "");
        return command;
    }

    // Stage-2 lazy launch on the ROOT Ready interpreter (never a cached
    // interpreter copy): portable_bootstrap activates the indexed python.zip,
    // the resource root, and the physical site-packages skeleton. Agent-4's
    // contract: sys.path order archive, resource, site-packages, runtime.
    static LaunchCommand BuildLazyLaunch(string root, string lazyRoot, bool debug, bool importOnly)
    {
        string pythonDir = Path.Combine(root, "runtime", "python");
        string python = Path.Combine(pythonDir, debug ? "python.exe" : "pythonw.exe");
        if (!debug && !File.Exists(python)) python = Path.Combine(pythonDir, "python.exe");
        if (debug && !File.Exists(python)) python = Path.Combine(pythonDir, "pythonw.exe");
        if (!File.Exists(python)) return null;
        string runtimeRoot = Path.Combine(lazyRoot, "runtime");
        string resourceRoot = Path.Combine(runtimeRoot, "app");
        string archive = Path.Combine(resourceRoot, "python.zip");
        LaunchCommand command = new LaunchCommand();
        command.Python = python;
        command.WorkingDirectory = root;
        command.Arguments = "-I \"" + Path.Combine(runtimeRoot, PortableBootstrapFileName) + "\""
            + " --portable-root \"" + root + "\""
            + " --resource-root \"" + resourceRoot + "\""
            + " --runtime-root \"" + runtimeRoot + "\""
            + " --archive \"" + archive + "\""
            + " --entry-module puripuly_heart.main"
            + (importOnly ? " --import-only" : "")
            + " --" + (debug ? " --debug-ui-preview" : "");
        return command;
    }

    static string ResolveCachedPayload(string root, string generationId)
    {
        if (generationId == null) return null;
        string payload = Path.Combine(root, "var", "cache", "portable_runtime", generationId, "payload");
        if (!File.Exists(Path.Combine(payload, "runtime", "python", "python.exe"))) return null;
        if (!File.Exists(Path.Combine(payload, "runtime", "python", CachedBootstrapFileName))) return null;
        if (!File.Exists(Path.Combine(payload, "runtime", "python", PortableBootstrapFileName))) return null;
        return payload;
    }

    // Stage-2 lazy (indexed-ZIP) packed payload, per the agreed contract:
    //   var/cache/portable_runtime/<gen>/lazy/complete.pplcache = "<gen>\nlazy-v1\n"
    //     (routing hint; the native-owned lazy manifest beside it binds
    //     digests and owned paths)
    //   runtime/portable_bootstrap.py + runtime/_puripuly_native_runtime.py
    //   runtime/app/            (resource root; python.zip + physical data)
    //   runtime/app/python.zip  (indexed Python archive)
    //   runtime/site-packages/  (physical native/data siblings)
    // The interpreter itself comes from the root Ready bootstrap, never from
    // the cache. A missing or foreign marker fails closed — never a silent
    // fallback to the full-cache launch.
    const string LazyCacheIdentity = "lazy-v1";

    static string ResolveLazyPayload(string root, string generationId)
    {
        if (generationId == null) return null;
        string lazy = Path.Combine(root, "var", "cache", "portable_runtime", generationId, "lazy");
        string completion = Path.Combine(lazy, "complete.pplcache");
        if (!File.Exists(completion)) return null;
        try
        {
            byte[] expected = new System.Text.UTF8Encoding(false).GetBytes(
                generationId + "\n" + LazyCacheIdentity + "\n");
            byte[] actual = File.ReadAllBytes(completion);
            if (actual.Length != expected.Length) return null;
            for (int i = 0; i < expected.Length; i++)
                if (actual[i] != expected[i]) return null;
        }
        catch { return null; }
        if (!File.Exists(Path.Combine(lazy, "runtime", PortableBootstrapFileName))) return null;
        if (!File.Exists(Path.Combine(lazy, "runtime", "_puripuly_native_runtime.py"))) return null;
        if (!File.Exists(Path.Combine(lazy, "runtime", "app", "python.zip"))) return null;
        if (!Directory.Exists(Path.Combine(lazy, "runtime", "app"))) return null;
        if (!Directory.Exists(Path.Combine(lazy, "runtime", "site-packages"))) return null;
        return lazy;
    }

    // Finalized Unpacked copies have no packs and currently report
    // incomplete; a complete root payload still launches directly, exactly like
    // ordinary Unpacked. Only the presence of the root Python is required here —
    // StartProgram performs its own checks before starting.
    static bool FinalizedUnpackedFallback(string root, StatusInfo status)
    {
        if (status == null || status.SelectedMode != "unpacked" || status.CanLaunch == true) return false;
        return File.Exists(Path.Combine(root, "runtime", "python", "python.exe"))
            || File.Exists(Path.Combine(root, "runtime", "python", "pythonw.exe"));
    }

    // Decides whether an explicit prepare may run: an unprepared Ready
    // state (observed ready, not launchable, native first_run) whose
    // packs and payload are healthy enough for the Ready self-target.
    // Corrupt or missing packs, interrupted operations, and mixed-generation
    // caches return null and must fail without any mutation.
    static string PlanPreparation(StatusInfo status)
    {
        if (status == null || status.Observed == null) return null;
        // Recovery comes first: never prepare over an interrupted operation.
        if (StatusRecoveryPending(status)) return null;
        if (status.Observed != "ready" || status.CanLaunch == true) return null;
        bool firstRun = status.FirstRun ?? true;
        if (!firstRun) return null;
        if (status.OperationState != null && status.OperationState != "idle") return null;
        foreach (string code in status.IssueCodes)
        {
            if (code == "PACK_INVALID" || code == "PACK_VOLUME_INVALID" ||
                code == "PAYLOAD_INVALID" || code == "PAYLOAD_UNOWNED_FILE" ||
                code == "PAYLOAD_INCOMPLETE" || code == "DEVELOPMENT_DIRTY" ||
                code == "TRANSITION_INTERRUPTED" || code == "CACHE_GENERATION_MISMATCH") return null;
        }
        return "prepare";
    }

    static string ReadObservedState(string json)
    {
        try
        {
            Dictionary<string, object> document = new JavaScriptSerializer().DeserializeObject(json) as Dictionary<string, object>;
            return JsonString(document, "observed_state");
        }
        catch { return null; }
    }

    static void WriteUnavailable(string command)
    {
        Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"" + command
            + "\",\"issue_codes\":[\"RUNTIME_TOOL_UNAVAILABLE\"],\"available_actions\":[]}");
        Console.Error.WriteLine("Portable state tool is not available.");
    }

    static int CliUsage()
    {
        Console.Error.WriteLine("Usage: start.exe --cli status [--json] | --cli check [--json] | --cli verify [--json] | --cli set ready|unpacked|development [--yes] [--json] | --cli prepare [--json] | --cli recover [--yes] [--json] | --cli ensure-backend asr-cpu|asr-vulkan|asr-cuda [--json] | --cli launch-command [--debug] [--json] | --cli finalize-legacy [--yes] [--json] | --cli log-path [--json]");
        return 2;
    }

    static int WriteMutationRejected(string command, string target, string issueCode, bool json)
    {
        if (json)
        {
            Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"" + command + "\",\"target\":\""
                + target + "\",\"result\":\"rejected\",\"issue_codes\":[\"" + issueCode + "\"]}");
        }
        string messageKey = "gate_required";
        if (issueCode == "CONFIRMATION_REQUIRED") messageKey = "confirm_required";
        else if (issueCode == "UNSUPPORTED_TRANSITION") messageKey = "unsupported_transition";
        Console.Error.WriteLine(StateText(messageKey));
        return 2;
    }

    static string ResolveSelectedMode(string root)
    {
        string tool;
        if (!FindNativeTool(root, out tool)) return null;
        NativeResult probe = RunNativeStatus(root, false);
        if (probe.ExitCode != 0 && probe.StdOut.Length == 0) return null;
        StatusInfo status = ReadStatusInfo(probe.StdOut);
        if (status == null) return null;
        if (status.SelectedMode != null) return status.SelectedMode;
        return status.Observed;
    }

    static NativeResult RunCliMutation(string root, string target, bool yes)
    {
        // The native transition to Unpacked integrates pack deletion and
        // finalization; no separate finalize call is ever chained here.
        return RunNativeTransition(root, target, yes);
    }

    // Legacy recovery only: intermediate Unpacked copies created before pack
    // deletion was integrated into the Unpacked transition still retain pack
    // volumes. This command finalizes exactly those; the normal transition
    // graph never uses it.
    static int RunCliFinalizeLegacy(string root, string[] args)
    {
        // args: --cli finalize-legacy [--yes] [--json]
        if (args.Length > 4) return CliUsage();
        bool yes = false, json = false;
        for (int i = 2; i < args.Length; i++)
        {
            if (args[i] == "--yes") { if (yes) return CliUsage(); yes = true; }
            else if (args[i] == "--json") { if (json) return CliUsage(); json = true; }
            else return CliUsage();
        }
        string mutationTool;
        StateToolMode mode = ResolveStateTool(root, out mutationTool);
        if (mode == StateToolMode.Unavailable)
        {
            if (DevelopmentBuildPresent(root))
                return WriteMutationRejected("finalize-standard", "unpacked", "MUTATION_GATE_REQUIRED", json);
            WriteUnavailable("finalize-standard");
            return 2;
        }
        string selected = ResolveSelectedMode(root);
        StatusInfo status = null;
        string tool;
        if (FindNativeTool(root, out tool))
        {
            NativeResult probe = RunNativeStatus(root, false);
            status = ReadStatusInfo(probe.StdOut);
        }
        bool legacyIntermediate = selected == "unpacked" && status != null && status.PackHealth != null
            && status.PackHealth.Count > 0 && !PackHealthAllAbsent(status.PackHealth);
        if (!legacyIntermediate)
            return WriteMutationRejected("finalize-standard", "unpacked", "UNSUPPORTED_TRANSITION", json);
        if (!yes)
            return WriteMutationRejected("finalize-standard", "unpacked", "CONFIRMATION_REQUIRED", json);
        NativeResult result = RunNativeFinalize(root);
        if (json)
        {
            Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"finalize-standard\",\"target\":\"unpacked\",\"result\":\""
                + (result.ExitCode == 0 ? "ok" : "failed") + "\"}");
        }
        else
        {
            Console.Out.Write(result.StdOut);
            if (result.StdOut.Length > 0 && !result.StdOut.EndsWith("\n")) Console.Out.WriteLine();
        }
        Console.Error.Write(result.StdErr);
        if (result.StdErr.Length > 0 && !result.StdErr.EndsWith("\n")) Console.Error.WriteLine();
        return result.ExitCode;
    }

    // A development build on disk without the fixture gate means this is not an
    // isolated test copy: mutations stay disabled with MUTATION_GATE_REQUIRED.
    static bool DevelopmentBuildPresent(string root)
    {
        return File.Exists(Path.Combine(root, "var", "cache", "portable_lzham", "build", "portable_archive.exe"));
    }

    static int RunCliSet(string root, string[] args)
    {
        // args: --cli set <ready|unpacked|development> [--yes] [--json]
        // "hybrid" is not a public standard-v1 target anymore; the Ready
        // self-target prepares/repairs the packed Ready cache.
        if (args.Length < 3 || args.Length > 5) return CliUsage();
        string target = args[2];
        if (target != "ready" && target != "unpacked" && target != "development")
            return CliUsage();
        bool yes = false, json = false;
        for (int i = 3; i < args.Length; i++)
        {
            if (args[i] == "--yes") { if (yes) return CliUsage(); yes = true; }
            else if (args[i] == "--json") { if (json) return CliUsage(); json = true; }
            else return CliUsage();
        }
        // Mutations require a mutation-capable tool: the production runtime tool
        // (no environment gate, receives --production) or the development build
        // behind the explicit test-only fixture gate (receives --fixture).
        string mutationTool;
        StateToolMode mode = ResolveStateTool(root, out mutationTool);
        if (mode == StateToolMode.Unavailable)
        {
            if (DevelopmentBuildPresent(root))
                return WriteMutationRejected("transition-standard", target, "MUTATION_GATE_REQUIRED", json);
            WriteUnavailable("transition-standard");
            return 2;
        }
        // Enforce the transition graph before invoking the tool, from a fresh
        // cheap status read. A legacy raw-Hybrid folder reports selected
        // "ready" with legacy_selected_mode "hybrid" and accepts only the
        // Ready self-prepare/repair.
        NativeResult probe = RunNativeStatus(root, false);
        StatusInfo status = ReadStatusInfo(probe.StdOut);
        string selected = status != null && status.SelectedMode != null ? status.SelectedMode : null;
        if (selected == null && status != null) selected = status.Observed;
        if (selected == null) return WriteMutationRejected("transition-standard", target, "MUTATION_GATE_REQUIRED", json);
        bool legacyHybrid = status != null && status.LegacySelectedMode == "hybrid";
        if (!TransitionAllowed(selected, legacyHybrid, target))
            return WriteMutationRejected("transition-standard", target, "UNSUPPORTED_TRANSITION", json);
        if (TargetNeedsConfirmation(selected, target) && !yes)
            return WriteMutationRejected("transition-standard", target, "CONFIRMATION_REQUIRED", json);
        NativeResult result = RunCliMutation(root, target, yes);
        if (result.ExitCode == 0) NoteTransitionResult(root, target);
        if (json)
        {
            if (result.ExitCode == 0)
            {
                Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"transition-standard\",\"target\":\""
                    + target + "\",\"result\":\"ok\"}");
            }
            else
            {
                Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"transition-standard\",\"target\":\""
                    + target + "\",\"result\":\"failed\",\"exit_code\":" + result.ExitCode + "}");
            }
        }
        else
        {
            Console.Out.Write(result.StdOut);
            if (result.StdOut.Length > 0 && !result.StdOut.EndsWith("\n")) Console.Out.WriteLine();
        }
        Console.Error.Write(result.StdErr);
        if (result.StdErr.Length > 0 && !result.StdErr.EndsWith("\n")) Console.Error.WriteLine();
        return result.ExitCode;
    }

    static int RunCliPrepare(string root, string[] args)
    {
        // args: --cli prepare [--json] — headless form of the gated launch
        // decision: prepare an unprepared Ready state through the
        // Ready self-target (which also rebuilds a cleared prepared cache
        // when the packs are healthy).
        if (args.Length > 3) return CliUsage();
        bool json = args.Length == 3;
        if (json && args[2] != "--json") return CliUsage();
        string mutationTool;
        if (ResolveStateTool(root, out mutationTool) == StateToolMode.Unavailable)
        {
            if (DevelopmentBuildPresent(root))
                return WriteMutationRejected("prepare", "ready", "MUTATION_GATE_REQUIRED", json);
            WriteUnavailable("prepare");
            return 2;
        }
        NativeResult probe = RunNativeStatus(root, false);
        StatusInfo status = ReadStatusInfo(probe.StdOut);
        string plan = PlanPreparation(status);
        if (plan == null)
        {
            bool launchable = status != null && status.CanLaunch == true;
            bool recoveryPending = StatusRecoveryPending(status);
            if (recoveryPending && launchable)
            {
                // Honest result: never ok/action=none with exit 0 while a
                // recovery is pending. Exit 3 documents recovery_required;
                // no mutation is invoked.
                if (json)
                {
                    string observed = status != null && status.Observed != null ? status.Observed : "unknown";
                    string selected = status != null && status.SelectedMode != null ? status.SelectedMode : "unknown";
                    string codes = status != null && status.IssueCodes.Count > 0
                        ? JsonStringArray(status.IssueCodes) : "[\"TRANSITION_INTERRUPTED\"]";
                    Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"prepare\",\"result\":\"recovery_required\",\"action\":\"none\",\"observed_state\":\""
                        + observed + "\",\"selected_mode\":\"" + selected + "\",\"issue_codes\":" + codes + "}");
                }
                Console.Error.WriteLine(StateText("recovery_required_note"));
                return 3;
            }
            if (json)
            {
                string observed = status != null && status.Observed != null ? status.Observed : "unknown";
                string selected = status != null && status.SelectedMode != null ? status.SelectedMode : "unknown";
                string codes = status != null && status.IssueCodes.Count > 0
                    ? JsonStringArray(status.IssueCodes) : "[\"STATE_NOT_LAUNCHABLE\"]";
                Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"prepare\",\"result\":\""
                    + (launchable ? "ok" : "rejected") + "\",\"action\":\"none\",\"observed_state\":\""
                    + observed + "\",\"selected_mode\":\"" + selected + "\",\"issue_codes\":" + codes + "}");
            }
            if (!launchable)
                Console.Error.WriteLine(StateText("cannot_start")
                    + (status != null && status.IssueCodes.Count > 0 ? " " + String.Join(", ", status.IssueCodes.ToArray()) : ""));
            return launchable ? 0 : 2;
        }
        NativeResult result = RunNativeTransition(root, "ready", false);
        if (result.ExitCode == 0) NoteTransitionResult(root, "ready");
        if (json)
        {
            if (result.ExitCode == 0)
            {
                Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"prepare\",\"result\":\"ok\",\"action\":\""
                    + plan + "\"}");
            }
            else
            {
                Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"prepare\",\"result\":\"failed\",\"action\":\""
                    + plan + "\",\"exit_code\":" + result.ExitCode + "}");
            }
        }
        else
        {
            Console.Out.Write(result.StdOut);
            if (result.StdOut.Length > 0 && !result.StdOut.EndsWith("\n")) Console.Out.WriteLine();
        }
        Console.Error.Write(result.StdErr);
        if (result.StdErr.Length > 0 && !result.StdErr.EndsWith("\n")) Console.Error.WriteLine();
        return result.ExitCode;
    }

    // Headless recovery: invoke the native recover-standard command with the
    // same gating as GUI recovery. A fresh cheap status read gates the call —
    // when nothing is pending the launcher mirrors the native missing-journal
    // rejection without invoking any mutation. Native recovery JSON is passed
    // through verbatim so agents can consume the documented contract.
    static int RunCliRecover(string root, string[] args)
    {
        // args: --cli recover [--yes] [--json]
        if (args.Length > 4) return CliUsage();
        bool yes = false, json = false;
        for (int i = 2; i < args.Length; i++)
        {
            if (args[i] == "--yes") { if (yes) return CliUsage(); yes = true; }
            else if (args[i] == "--json") { if (json) return CliUsage(); json = true; }
            else return CliUsage();
        }
        string mutationTool;
        if (ResolveStateTool(root, out mutationTool) == StateToolMode.Unavailable)
        {
            if (DevelopmentBuildPresent(root))
                return WriteMutationRejected("recover-standard", "recovery", "MUTATION_GATE_REQUIRED", json);
            WriteUnavailable("recover-standard");
            return 2;
        }
        NativeResult probe = RunNativeStatus(root, false);
        StatusInfo status = ReadStatusInfo(probe.StdOut);
        if (status != null && !StatusRecoveryPending(status))
        {
            if (json)
            {
                Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"recover-standard\",\"result\":\"rejected\",\"action\":\"none\",\"issue_codes\":[\"RECOVERY_JOURNAL_MISSING\"]}");
            }
            Console.Error.WriteLine(StateText("recovery_required_note"));
            return 2;
        }
        NativeResult result = RunNativeRecover(root, yes);
        if (result.ExitCode == 0) NoteTransitionResult(root, null);
        if (json)
        {
            string stdout = result.StdOut.TrimStart();
            if (stdout.StartsWith("{"))
            {
                Console.Out.Write(result.StdOut);
                if (!result.StdOut.EndsWith("\n")) Console.Out.WriteLine();
            }
            else
            {
                Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"recover-standard\",\"result\":\""
                    + (result.ExitCode == 0 ? "recovered" : "failed") + "\",\"exit_code\":" + result.ExitCode + "}");
            }
        }
        else
        {
            Console.Out.Write(result.StdOut);
            if (result.StdOut.Length > 0 && !result.StdOut.EndsWith("\n")) Console.Out.WriteLine();
        }
        Console.Error.Write(result.StdErr);
        if (result.StdErr.Length > 0 && !result.StdErr.EndsWith("\n")) Console.Error.WriteLine();
        return result.ExitCode;
    }

    // Headless backend preparation for the lazy packed state: forward to the native
    // ensure-backend-standard command (additive, fixed-feature, never
    // destructive — no --yes exists) and pass its pplstate-backend-v1 JSON
    // through verbatim. Absent backends never block base launch; nothing
    // here inspects user data.
    static int RunCliEnsureBackend(string root, string[] args)
    {
        // args: --cli ensure-backend <asr-cpu|asr-vulkan|asr-cuda> [--json]
        if (args.Length < 3 || args.Length > 4) return CliUsage();
        string feature = args[2];
        if (!KnownBackendFeature(feature)) return CliUsage();
        bool json = args.Length == 4;
        if (json && args[3] != "--json") return CliUsage();
        string mutationTool;
        if (ResolveStateTool(root, out mutationTool) == StateToolMode.Unavailable)
        {
            if (DevelopmentBuildPresent(root))
                return WriteMutationRejected("ensure-backend-standard", feature, "MUTATION_GATE_REQUIRED", json);
            WriteUnavailable("ensure-backend-standard");
            return 2;
        }
        NativeResult result = RunNativeEnsureBackend(root, feature);
        if (result.ExitCode == 0) NoteBackendResult(root, feature, true);
        else NoteBackendResult(root, feature, false);
        if (json)
        {
            string stdout = result.StdOut.TrimStart();
            if (stdout.StartsWith("{"))
            {
                Console.Out.Write(result.StdOut);
                if (!result.StdOut.EndsWith("\n")) Console.Out.WriteLine();
            }
            else
            {
                Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"ensure-backend-standard\",\"feature\":\""
                    + feature + "\",\"result\":\"" + (result.ExitCode == 0 ? "prepared" : "failed")
                    + "\",\"exit_code\":" + result.ExitCode + "}");
            }
        }
        else
        {
            Console.Out.Write(result.StdOut);
            if (result.StdOut.Length > 0 && !result.StdOut.EndsWith("\n")) Console.Out.WriteLine();
        }
        Console.Error.Write(result.StdErr);
        if (result.StdErr.Length > 0 && !result.StdErr.EndsWith("\n")) Console.Error.WriteLine();
        return result.ExitCode;
    }

    // Additive backends summary for launch-command JSON consumers: native
    // BACKEND_* issue codes flow through issue_codes; the per-feature state
    // block is passed through verbatim. Absent backends never block the base
    // launch command (user-data boundary: native does not know "required").
    static string BackendsJson(StatusInfo status)
    {
        if (status == null || status.Backends == null || status.Backends.Count == 0) return "";
        return ",\"backends\":" + new JavaScriptSerializer().Serialize(status.Backends);
    }

    // Additive cache_mode for launch-command JSON consumers (none|full|lazy);
    // tools that do not report it keep the historical full-cache behavior.
    static string CacheModeJson(StatusInfo status)
    {
        string mode = status != null && status.CacheMode != null ? status.CacheMode : "full";
        return ",\"cache_mode\":\"" + mode + "\"";
    }

    static int RunCliLaunchCommand(string root, string[] args)
    {
        // args: --cli launch-command [--debug] [--json] — read-only resolution of the exact
        // command gated Launch would start, for headless verification. Never mutates.
        if (args.Length > 4) return CliUsage();
        bool json = false, debug = false;
        for (int i = 2; i < args.Length; i++)
        {
            if (args[i] == "--json") { if (json) return CliUsage(); json = true; }
            else if (args[i] == "--debug") { if (debug) return CliUsage(); debug = true; }
            else return CliUsage();
        }
        string tool;
        if (!FindNativeTool(root, out tool))
        {
            WriteUnavailable("launch-command");
            return 2;
        }
        NativeResult probe = RunNativeStatus(root, false);
        StatusInfo status = ReadStatusInfo(probe.StdOut);
        LaunchCommand command = null;
        string source = null;
        // A launchable Ready state runs from the verified prepared
        // generation cache (this also covers legacy raw-Hybrid folders, which
        // the native tool reports as ready with a prepared cache). cache_mode
        // "lazy" with a Stage-2 lazy marker selects the indexed-ZIP launch;
        // otherwise the cached-source launch is used — the Stage 1 lazy base
        // keeps the exact full-cache layout and command line, so the two are
        // the same code path. A present-but-foreign Stage-2 marker never
        // reroutes into the indexed-ZIP launch (fail closed on that choice).
        if (status != null && status.Observed == "ready" && status.CanLaunch == true)
        {
            string lazyRoot = (status.CacheMode ?? "full") == "lazy"
                ? ResolveLazyPayload(root, status.GenerationId) : null;
            if (lazyRoot != null)
            {
                command = BuildLazyLaunch(root, lazyRoot, debug, false);
                source = "compact-cache";
            }
            else
            {
                string payload = ResolveCachedPayload(root, status.GenerationId);
                if (payload != null)
                {
                    command = BuildCachedLaunch(root, payload, debug, false);
                    source = "compact-cache";
                }
            }
        }
        else if ((status != null && status.Observed != "ready" && status.CanLaunch == true)
            || FinalizedUnpackedFallback(root, status))
        {
            // Development, Full installation (including finalized copies
            // without packs), and ordinary portable folders keep the direct
            // root launch.
            string pythonDir = Path.Combine(root, "runtime", "python");
            string python = Path.Combine(pythonDir, debug ? "python.exe" : "pythonw.exe");
            if (!debug && !File.Exists(python)) python = Path.Combine(pythonDir, "python.exe");
            if (debug && !File.Exists(python)) python = Path.Combine(pythonDir, "pythonw.exe");
            if (File.Exists(python))
            {
                command = new LaunchCommand();
                command.Python = python;
                command.WorkingDirectory = root;
                command.Arguments = "-m puripuly_heart.main" + (debug ? " --debug-ui-preview" : "");
                source = "portable-root";
            }
        }
        if (command == null)
        {
            bool launchable = status != null && status.CanLaunch == true;
            if (json)
            {
                string observed = status != null && status.Observed != null ? status.Observed : "unknown";
                string selected = status != null && status.SelectedMode != null ? status.SelectedMode : "unknown";
                string codes = status != null && status.IssueCodes.Count > 0
                    ? JsonStringArray(status.IssueCodes) : "[\"STATE_NOT_LAUNCHABLE\"]";
                Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"launch-command\",\"result\":\"rejected\",\"source\":\"none\",\"observed_state\":\""
                    + observed + "\",\"selected_mode\":\"" + selected + "\",\"issue_codes\":" + codes
                    + CacheModeJson(status) + BackendsJson(status) + "}");
            }
            Console.Error.WriteLine(StateText(launchable ? "cache_unavailable" : "cannot_start"));
            return 2;
        }
        if (json)
        {
            Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"launch-command\",\"result\":\"ok\",\"source\":\""
                + source + "\",\"python\":\"" + command.Python.Replace("\\", "\\\\") + "\",\"arguments\":\""
                + command.Arguments.Replace("\\", "\\\\").Replace("\"", "\\\"") + "\",\"working_directory\":\""
                + command.WorkingDirectory.Replace("\\", "\\\\") + "\""
                + CacheModeJson(status) + BackendsJson(status) + "}");
        }
        else
        {
            Console.Out.WriteLine("source=" + source);
            Console.Out.WriteLine("python=" + command.Python);
            Console.Out.WriteLine("arguments=" + command.Arguments);
            Console.Out.WriteLine("working_directory=" + command.WorkingDirectory);
        }
        return 0;
    }

    // Read-only locator: prints the shared diagnostic log path without
    // creating the directory or the file.
    static int RunCliLogPath(string root, string[] args)
    {
        // args: --cli log-path [--json]
        if (args.Length > 3) return CliUsage();
        bool json = args.Length == 3;
        if (json && args[2] != "--json") return CliUsage();
        string path = LogPath(root);
        if (json)
        {
            Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"log-path\",\"path\":\""
                + path.Replace("\\", "\\\\") + "\"}");
        }
        else
        {
            Console.Out.WriteLine(path);
        }
        return 0;
    }

    static int RunCli(string root, string[] args)
    {
        // Keep CLI output stable across system locales (JSON stays ASCII, but
        // localized messages should not depend on the OEM code page).
        try { Console.OutputEncoding = new System.Text.UTF8Encoding(false); }
        catch { }
        if (args.Length < 2 || args[0] != "--cli") return CliUsage();
        string command = args[1];
        // log-path is a pure locator: it must not create the log or its directory.
        if (command == "log-path") return RunCliLogPath(root, args);

        // Only mutating commands keep a diagnostic log. Read-only commands
        // (status/check/verify, launch-command) perform zero log file I/O —
        // not even on failure — so they keep working on read-only media.
        bool loggedCommand = command == "set" || command == "prepare" || command == "recover"
            || command == "ensure-backend" || command == "finalize-legacy";
        string opId = null;
        if (loggedCommand)
        {
            pendingLauncherStart = "cli " + command;
            Dictionary<string, object> fields = new Dictionary<string, object>();
            fields["command"] = Trunc(String.Join(" ", args));
            opId = BeginOperation(root, "cli-" + command, fields);
        }
        int code;
        try
        {
            code = RunCliInner(root, args);
        }
        catch (Exception ex)
        {
            // Read-only commands stay log-free even when they crash; mutating
            // commands record the exception for diagnosis.
            if (loggedCommand) LogException(root, opId, ex);
            code = 2;
        }
        if (loggedCommand) EndOperation(root, opId, code == 0, "exit_code=" + code);
        return code;
    }

    static int RunCliInner(string root, string[] args)
    {
        string command = args[1];
        if (command == "set") return RunCliSet(root, args);
        if (command == "prepare") return RunCliPrepare(root, args);
        if (command == "recover") return RunCliRecover(root, args);
        if (command == "ensure-backend") return RunCliEnsureBackend(root, args);
        if (command == "launch-command") return RunCliLaunchCommand(root, args);
        if (command == "finalize-legacy") return RunCliFinalizeLegacy(root, args);
        if (args.Length > 3) return CliUsage();
        if (args.Length == 3 && args[2] != "--json") return CliUsage();
        bool verify;
        if (command == "status") verify = false;
        else if (command == "check" || command == "verify") verify = true;
        else return CliUsage();

        NativeResult result = RunNativeStatus(root, verify);
        string nativeCommand = verify ? "verify-standard" : "status-standard";
        if (!result.Available)
        {
            WriteUnavailable(nativeCommand);
            return 2;
        }
        if (result.StdOut.Length == 0)
        {
            Console.Out.WriteLine("{\"schema\":\"pplstate-launcher-v1\",\"command\":\"" + nativeCommand
                + "\",\"issue_codes\":[\"RUNTIME_TOOL_FAILED\"],\"available_actions\":[]}");
        }
        else
        {
            Console.Out.Write(result.StdOut);
            if (!result.StdOut.EndsWith("\n")) Console.Out.WriteLine();
        }
        Console.Error.Write(result.StdErr);
        if (result.StdErr.Length > 0 && !result.StdErr.EndsWith("\n")) Console.Error.WriteLine();
        return result.StdOut.Length == 0 && result.ExitCode == 0 ? 2 : result.ExitCode;
    }

    // ---------------- GUI ----------------

    static string uiRoot;
    static Form mainForm;
    static Panel mainPanel, maintPanel, progressPanel;
    static Label noteLabel, progressLabel, progressDetail, recoveryLabel;
    static ProgressBar progressBar;
    static Button btnLaunch, btnDebug, btnMaint, btnExit, btnState;
    static Button btnCleanData, btnCleanPyCache, btnCleanCacheFolder;
    static Button btnRestoreCache, btnBack, btnRecover, btnPrepareBackend;
    static string uiObserved = "";
    static LauncherFlags uiFlags;

    static Button[] AllButtons()
    {
        return new Button[] {
            btnLaunch, btnDebug, btnMaint, btnExit, btnState,
            btnCleanData, btnCleanPyCache, btnCleanCacheFolder,
            btnRestoreCache, btnBack, btnRecover, btnPrepareBackend };
    }

    static void SetButtonsEnabled(bool enabled)
    {
        foreach (Button button in AllButtons())
        {
            if (button != null) button.Enabled = enabled;
        }
    }

    static void ShowMainPanel()
    {
        mainPanel.Visible = true;
        maintPanel.Visible = false;
        progressPanel.Visible = false;
        mainForm.AcceptButton = btnLaunch;
    }

    static void ShowMaintenancePanel()
    {
        mainPanel.Visible = false;
        maintPanel.Visible = true;
        progressPanel.Visible = false;
        mainForm.AcceptButton = null;
    }

    // Runs a native mutation (or any long operation) with the launch/state
    // buttons disabled and a simple progress view. On completion the caller
    // returns to the main window; there is no mid-operation cancel.
    static void RunOperation(string progressText, Func<NativeResult> work, Action<NativeResult> done)
    {
        mainPanel.Visible = false;
        maintPanel.Visible = false;
        progressPanel.Visible = true;
        mainForm.AcceptButton = null;
        progressLabel.Text = progressText;
        SetButtonsEnabled(false);
        ThreadPool.QueueUserWorkItem(delegate(object state)
        {
            NativeResult result;
            try { result = work(); }
            catch (Exception ex)
            {
                result = new NativeResult();
                result.Available = true;
                result.ExitCode = 2;
                result.StdErr = ex.Message;
            }
            try
            {
                if (mainForm.IsDisposed) return;
                mainForm.BeginInvoke(new MethodInvoker(delegate()
                {
                    ShowMainPanel();
                    SetButtonsEnabled(true);
                    done(result);
                }));
            }
            catch { }
        });
    }

    // Friendly failure dialog: everyday wording up front, technical codes and
    // tool output only under Details; the actual diagnostic log path is shown
    // with an action that opens its folder. Retry returns to the main window
    // while Exit closes the launcher. The previous state is preserved by the caller.
    // Dialog action buttons are sized to their localized text and anchored to
    // the real client area (re-aligned in the Shown handler), so no
    // translation or DPI/font scaling can push them past the dialog border.
    const int DialogActionMargin = 16;
    const int DialogActionGap = 10;

    static int DialogButtonWidth(string text, Font font, int minimum)
    {
        return Math.Max(minimum, TextRenderer.MeasureText(text ?? "", font).Width + 30);
    }

    // Test-only UI scaling hook for layout verification: UI Automation tests
    // emulate a larger system font through this variable. Never set in real
    // installations; it scales dialog geometry only, never state behavior.
    static void ApplyUiTestScale(Form dialog)
    {
        string value = Environment.GetEnvironmentVariable("PURIPULY_UI_TEST_SCALE");
        if (String.IsNullOrEmpty(value)) return;
        float percent;
        if (!float.TryParse(value, NumberStyles.Float, CultureInfo.InvariantCulture, out percent)
            || percent < 50f || percent > 300f) return;
        dialog.AutoScaleMode = AutoScaleMode.Font;
        dialog.Font = new Font(dialog.Font.FontFamily, dialog.Font.Size * percent / 100f);
        dialog.PerformAutoScale();
    }

    static DialogResult ShowErrorDialog(string friendly, string details)
    {
        using (Form dialog = new Form())
        {
            dialog.Text = StateText("error_title");
            dialog.FormBorderStyle = FormBorderStyle.FixedDialog;
            dialog.StartPosition = FormStartPosition.CenterParent;
            dialog.BackColor = BG;
            dialog.MaximizeBox = false;
            dialog.MinimizeBox = false;
            dialog.Size = new Size(480, 214);

            Label message = new Label();
            message.Text = friendly;
            message.Font = new Font("Segoe UI", 10);
            message.ForeColor = FG;
            message.BackColor = BG;
            message.AutoSize = false;
            message.Size = new Size(444, 58);
            message.Location = new Point(14, 12);

            // The real log location, so support can ask for the right file.
            Label logPath = new Label();
            logPath.Text = StateText("log_caption") + LogPath(uiRoot ?? "");
            logPath.Font = new Font("Segoe UI", 8);
            logPath.ForeColor = FG3;
            logPath.BackColor = BG;
            logPath.AutoSize = false;
            logPath.Size = new Size(444, 26);
            logPath.Location = new Point(14, 70);

            TextBox detailsBox = new TextBox();
            detailsBox.Multiline = true;
            detailsBox.ReadOnly = true;
            detailsBox.BackColor = BG2;
            detailsBox.ForeColor = FG2;
            detailsBox.Font = new Font("Consolas", 9);
            detailsBox.Size = new Size(444, 120);
            detailsBox.Location = new Point(14, 112);
            detailsBox.Visible = false;
            detailsBox.Text = details ?? "";

            Button btnDetails = new Button();
            btnDetails.Text = StateText("details");
            btnDetails.Font = new Font("Segoe UI", 9);
            btnDetails.Size = new Size(DialogButtonWidth(btnDetails.Text, btnDetails.Font, 90), 30);
            btnDetails.Location = new Point(14, 112);
            btnDetails.FlatStyle = FlatStyle.Flat;
            btnDetails.BackColor = BG3;
            btnDetails.ForeColor = FG;

            Button btnOpenLog = new Button();
            btnOpenLog.Text = StateText("open_log_folder");
            btnOpenLog.Font = new Font("Segoe UI", 9);
            btnOpenLog.Size = new Size(DialogButtonWidth(btnOpenLog.Text, btnOpenLog.Font, 110), 30);
            btnOpenLog.Location = new Point(14, 112);
            btnOpenLog.FlatStyle = FlatStyle.Flat;
            btnOpenLog.BackColor = BG3;
            btnOpenLog.ForeColor = FG;
            btnOpenLog.Click += delegate(object sender, EventArgs e)
            {
                try
                {
                    string dir = LogDirectory(uiRoot ?? "");
                    Directory.CreateDirectory(dir);
                    Process.Start(new ProcessStartInfo("explorer.exe", "\"" + dir + "\"") { UseShellExecute = true });
                }
                catch { }
            };

            Button btnRetry = new Button();
            btnRetry.Text = StateText("retry");
            btnRetry.Font = new Font("Segoe UI", 9);
            btnRetry.Size = new Size(DialogButtonWidth(btnRetry.Text, btnRetry.Font, 90), 30);
            btnRetry.Location = new Point(14, 150);
            btnRetry.FlatStyle = FlatStyle.Flat;
            btnRetry.BackColor = BG3;
            btnRetry.ForeColor = ACCENT_GREEN;
            btnRetry.DialogResult = DialogResult.Retry;
            dialog.AcceptButton = btnRetry;

            Button btnExit = new Button();
            btnExit.Text = T[4];
            btnExit.Font = new Font("Segoe UI", 9);
            btnExit.Size = new Size(DialogButtonWidth(btnExit.Text, btnExit.Font, 72), 30);
            btnExit.Location = new Point(14, 150);
            btnExit.FlatStyle = FlatStyle.Flat;
            btnExit.BackColor = BG3;
            btnExit.ForeColor = ACCENT_RED;
            btnExit.DialogResult = DialogResult.Abort;
            dialog.CancelButton = btnExit;

            // Left group on the first row, right-aligned action pair on the
            // second; the Shown handler and the Details toggle re-anchor both
            // rows to the real client area so scaling can never overflow.
            Action alignButtons = delegate
            {
                int rowY = detailsBox.Visible ? 240 : 150;
                btnDetails.Location = new Point(14, 112);
                btnOpenLog.Location = new Point(14 + btnDetails.Width + 8, 112);
                btnExit.Location = new Point(
                    dialog.ClientSize.Width - DialogActionMargin - btnExit.Width, rowY);
                btnRetry.Location = new Point(btnExit.Left - 8 - btnRetry.Width, rowY);
            };
            btnDetails.Click += delegate(object sender, EventArgs e)
            {
                detailsBox.Visible = !detailsBox.Visible;
                dialog.Size = detailsBox.Visible ? new Size(480, 288) : new Size(480, 214);
                alignButtons();
            };

            dialog.Controls.Add(message);
            dialog.Controls.Add(logPath);
            dialog.Controls.Add(detailsBox);
            dialog.Controls.Add(btnDetails);
            dialog.Controls.Add(btnOpenLog);
            dialog.Controls.Add(btnRetry);
            dialog.Controls.Add(btnExit);
            ApplyUiTestScale(dialog);
            dialog.Shown += delegate(object sender, EventArgs e) { alignButtons(); };
            return dialog.ShowDialog(mainForm);
        }
    }

    static string ErrorDetails(NativeResult result, StatusInfo status)
    {
        System.Text.StringBuilder builder = new System.Text.StringBuilder();
        if (status != null && status.IssueCodes.Count > 0)
            builder.Append("codes: ").Append(String.Join(", ", status.IssueCodes.ToArray())).Append("\r\n");
        string err = result != null ? (result.StdErr ?? "").Trim() : "";
        if (err.Length > 0) builder.Append(err);
        return builder.ToString();
    }

    // The explicit packed-Ready first-run choice: Full installation
    // (default, with pack deletion), staying packed with the cache
    // prepared now (the internal prepared-cache state), or Development
    // environment (restore the development files). Closing without Continue
    // exits without mutation and never launches the application; the first-run
    // flag stays set, so the choice is offered again on the next start.
    static DialogResult ShowReadyDialog(out string target)
    {
        target = null;
        using (Form dialog = new Form())
        {
            dialog.Text = StateText("ready_title");
            dialog.FormBorderStyle = FormBorderStyle.FixedDialog;
            dialog.StartPosition = FormStartPosition.CenterParent;
            dialog.BackColor = BG;
            dialog.MaximizeBox = false;
            dialog.MinimizeBox = false;
            dialog.Size = new Size(460, 270);

            Label title = new Label();
            title.Text = StateText("ready_title");
            title.Font = new Font("Segoe UI", 13, FontStyle.Bold);
            title.ForeColor = ACCENT_BLUE;
            title.BackColor = BG;
            title.AutoSize = false;
            title.Size = new Size(424, 28);
            title.Location = new Point(16, 12);

            Label body = new Label();
            body.Text = StateText("ready_body");
            body.Font = new Font("Segoe UI", 9);
            body.ForeColor = FG;
            body.BackColor = BG;
            body.AutoSize = false;
            body.Size = new Size(424, 52);
            body.Location = new Point(16, 44);

            RadioButton optUnpacked = new RadioButton();
            optUnpacked.Text = StateText("choice_full");
            optUnpacked.Font = new Font("Segoe UI", 10);
            optUnpacked.ForeColor = FG;
            optUnpacked.BackColor = BG;
            optUnpacked.AutoSize = false;
            optUnpacked.Size = new Size(424, 24);
            optUnpacked.Location = new Point(20, 100);
            optUnpacked.Checked = true;

            RadioButton optDevelopment = new RadioButton();
            optDevelopment.Text = StateText("choice_development");
            optDevelopment.Font = new Font("Segoe UI", 10);
            optDevelopment.ForeColor = FG;
            optDevelopment.BackColor = BG;
            optDevelopment.AutoSize = false;
            optDevelopment.Size = new Size(424, 24);
            optDevelopment.Location = new Point(20, 152);

            Button btnContinue = new Button();
            btnContinue.Text = StateText("continue");
            btnContinue.Font = new Font("Segoe UI", 10);
            btnContinue.Size = new Size(DialogButtonWidth(btnContinue.Text, btnContinue.Font, 140), 34);
            btnContinue.Location = new Point(180, 196);
            btnContinue.FlatStyle = FlatStyle.Flat;
            btnContinue.BackColor = BG3;
            btnContinue.ForeColor = ACCENT_GREEN;
            btnContinue.FlatAppearance.BorderColor = ACCENT_GREEN;
            btnContinue.DialogResult = DialogResult.OK;
            dialog.AcceptButton = btnContinue;

            Button btnCancel = new Button();
            btnCancel.Text = T[4];
            btnCancel.Font = new Font("Segoe UI", 10);
            btnCancel.Size = new Size(DialogButtonWidth(btnCancel.Text, btnCancel.Font, 140), 34);
            // Design-time layout for the 444px client area of a 460px
            // FixedDialog; the Shown handler re-anchors to the real client area.
            btnCancel.Location = new Point(444 - DialogActionMargin - btnCancel.Width, 196);
            btnCancel.FlatStyle = FlatStyle.Flat;
            btnCancel.BackColor = BG3;
            btnCancel.ForeColor = ACCENT_RED;
            btnCancel.FlatAppearance.BorderColor = ACCENT_RED;
            btnCancel.DialogResult = DialogResult.Cancel;
            dialog.CancelButton = btnCancel;

            dialog.Controls.Add(title);
            dialog.Controls.Add(body);
            dialog.Controls.Add(optUnpacked);
            dialog.Controls.Add(optDevelopment);
            dialog.Controls.Add(btnContinue);
            dialog.Controls.Add(btnCancel);
            btnContinue.Location = new Point(
                btnCancel.Left - DialogActionGap - btnContinue.Width, btnCancel.Location.Y);
            ApplyUiTestScale(dialog);
            // A 460px FixedDialog has a 444px client area at 96 DPI; the Shown
            // handler re-anchors the action pair to the real client area so
            // localized text and DPI/font scaling can never overflow the border.
            dialog.Shown += delegate(object sender, EventArgs e)
            {
                int rowY = btnCancel.Location.Y;
                btnCancel.Location = new Point(
                    dialog.ClientSize.Width - DialogActionMargin - btnCancel.Width, rowY);
                btnContinue.Location = new Point(
                    btnCancel.Left - DialogActionGap - btnContinue.Width, rowY);
            };

            DialogResult result = dialog.ShowDialog(mainForm);
            if (result == DialogResult.OK)
            {
                // Full installation or Development restore; Ready is only a
                // technical publication state, not a third user mode.
                target = optUnpacked.Checked ? "unpacked" : "development";
            }
            return result;
        }
    }

    static bool ConfirmDestructiveState(string target)
    {
        string suffix = target == "unpacked" ? "remove_copy" : "compact_only";
        DialogResult answer = MessageBox.Show(StateText(suffix + "_body"), StateText(suffix + "_title"),
            MessageBoxButtons.YesNo, MessageBoxIcon.Warning, MessageBoxDefaultButton.Button2);
        return answer == DialogResult.Yes;
    }

    static void NoteReady()
    {
        noteLabel.Text = StateText("ready_note");
        noteLabel.ForeColor = ACCENT_GREEN;
    }

    // The explicit Development-environment choice of how this copy is stored:
    // the packed Ready publication or a Full installation. The caller passes the
    // freshly probed observed state; the dialog itself starts no background
    // work. Choices are enabled only in the Development environment; closing
    // without Apply changes nothing and never launches the application.
    static DialogResult ShowInstallationStateDialog(string observed, bool canMutate, out string target)
    {
        target = null;
        bool choicesEnabled = canMutate && observed == "development";
        using (Form dialog = new Form())
        {
            dialog.Text = StateText("section_state");
            dialog.FormBorderStyle = FormBorderStyle.FixedDialog;
            dialog.StartPosition = FormStartPosition.CenterParent;
            dialog.BackColor = BG;
            dialog.MaximizeBox = false;
            dialog.MinimizeBox = false;
            dialog.Size = new Size(460, 280);

            Label title = new Label();
            title.Text = StateText("section_state");
            title.Font = new Font("Segoe UI", 13, FontStyle.Bold);
            title.ForeColor = ACCENT_BLUE;
            title.BackColor = BG;
            title.AutoSize = false;
            title.Size = new Size(424, 28);
            title.Location = new Point(16, 12);

            Label current = new Label();
            current.Text = observed == null
                ? StateText("unavailable")
                : StateText("current") + ShortState(observed);
            current.Font = new Font("Segoe UI", 9);
            current.ForeColor = FG3;
            current.BackColor = BG;
            current.AutoSize = false;
            current.Size = new Size(424, 20);
            current.Location = new Point(16, 44);

            Label body = new Label();
            body.Text = choicesEnabled ? StateText("install_body") : StateText("unavailable");
            body.Font = new Font("Segoe UI", 9);
            body.ForeColor = FG;
            body.BackColor = BG;
            body.AutoSize = false;
            body.Size = new Size(424, 40);
            body.Location = new Point(16, 68);

            RadioButton optCompact = new RadioButton();
            optCompact.Text = StateText("choice_compact");
            optCompact.Font = new Font("Segoe UI", 10);
            optCompact.ForeColor = FG;
            optCompact.BackColor = BG;
            optCompact.AutoSize = false;
            optCompact.Size = new Size(424, 24);
            optCompact.Location = new Point(20, 116);
            // Ready is a publication action, not a user mode; Full installation
            // stays the default. Existing packed Ready copies keep launching.
            optCompact.Enabled = choicesEnabled;
            optCompact.Checked = false;

            RadioButton optFull = new RadioButton();
            optFull.Text = StateText("choice_full");
            optFull.Font = new Font("Segoe UI", 10);
            optFull.ForeColor = FG;
            optFull.BackColor = BG;
            optFull.AutoSize = false;
            optFull.Size = new Size(424, 24);
            optFull.Location = new Point(20, 142);
            optFull.Enabled = choicesEnabled;
            optFull.Checked = choicesEnabled;

            Button btnApply = new Button();
            btnApply.Text = StateText("apply");
            btnApply.Font = new Font("Segoe UI", 10);
            btnApply.Size = new Size(DialogButtonWidth(btnApply.Text, btnApply.Font, 140), 34);
            btnApply.Location = new Point(180, 188);
            btnApply.FlatStyle = FlatStyle.Flat;
            btnApply.BackColor = BG3;
            btnApply.ForeColor = choicesEnabled ? ACCENT_GREEN : FG3;
            btnApply.FlatAppearance.BorderColor = choicesEnabled ? ACCENT_GREEN : FG3;
            btnApply.Enabled = choicesEnabled;
            btnApply.DialogResult = DialogResult.OK;
            dialog.AcceptButton = btnApply;

            Button btnCancel = new Button();
            btnCancel.Text = T[4];
            btnCancel.Font = new Font("Segoe UI", 10);
            btnCancel.Size = new Size(DialogButtonWidth(btnCancel.Text, btnCancel.Font, 140), 34);
            // Design-time layout for the 444px client area of a 460px
            // FixedDialog; the Shown handler re-anchors to the real client area.
            btnCancel.Location = new Point(444 - DialogActionMargin - btnCancel.Width, 188);
            btnApply.Location = new Point(btnCancel.Left - DialogActionGap - btnApply.Width, 208);
            btnCancel.FlatStyle = FlatStyle.Flat;
            btnCancel.BackColor = BG3;
            btnCancel.ForeColor = ACCENT_RED;
            btnCancel.FlatAppearance.BorderColor = ACCENT_RED;
            btnCancel.DialogResult = DialogResult.Cancel;
            dialog.CancelButton = btnCancel;

            dialog.Controls.Add(title);
            dialog.Controls.Add(current);
            dialog.Controls.Add(body);
            dialog.Controls.Add(optCompact);
            dialog.Controls.Add(optFull);
            dialog.Controls.Add(btnApply);
            dialog.Controls.Add(btnCancel);
            ApplyUiTestScale(dialog);
            dialog.Shown += delegate(object sender, EventArgs e)
            {
                int rowY = btnCancel.Location.Y;
                btnCancel.Location = new Point(
                    dialog.ClientSize.Width - DialogActionMargin - btnCancel.Width, rowY);
                btnApply.Location = new Point(
                    btnCancel.Left - DialogActionGap - btnApply.Width, rowY);
            };

            DialogResult result = dialog.ShowDialog(mainForm);
            if (result == DialogResult.OK && choicesEnabled)
            {
                target = optCompact.Checked ? "ready" : "unpacked";
            }
            return result;
        }
    }

    // The "Installation state" item: probing here is user-requested work —
    // the main window itself never probes state in the background.
    static void OpenInstallationState()
    {
        string observed = null;
        string tool;
        if (FindNativeTool(uiRoot, out tool))
            observed = ReadObservedState(RunNativeStatus(uiRoot, false).StdOut);
        string ignored;
        bool canMutate = ResolveStateTool(uiRoot, out ignored) != StateToolMode.Unavailable;
        string target;
        if (ShowInstallationStateDialog(observed, canMutate, out target) != DialogResult.OK || target == null)
            return;
        // Destructive transitions (Ready retirement, pack deletion) confirm
        // before the operation; every operation returns to the main window.
        if (TargetNeedsConfirmation(observed, target) && !ConfirmDestructiveState(target)) return;
        StartTransition(target);
    }

    // Reconfigure the state controls from launcher flags reflecting a KNOWN
    // resulting state (never a fresh probe): the Installation state item only
    // in the Development environment, Restore cache only for a prepared
    // Ready state, and the calm non-modal recovery notice plus the
    // Recover action only while a recovery is actually pending. A null flags
    // value keeps the previous configuration. A valid ordinary or cached
    // launch is never blocked by the recovery notice.
    static void RefreshStateAndConfigure(LauncherFlags flags)
    {
        if (flags != null) uiFlags = flags;
        if (uiFlags == null) return;
        uiObserved = uiFlags.StateHint;
        string ignored;
        bool canMutate = ResolveStateTool(uiRoot, out ignored) != StateToolMode.Unavailable;
        btnState.Visible = canMutate && uiFlags.StateHint == "development";
        btnRestoreCache.Visible = canMutate && uiFlags.StateHint == "ready" && uiFlags.PreparedCache;
        recoveryLabel.Visible = canMutate && uiFlags.RecoveryPending;
        btnRecover.Visible = canMutate && uiFlags.RecoveryPending;
        // The Prepare-backend action appears only after the app/runtime first
        // reported this feature missing (on-demand; native never inspects
        // user data), and stays until preparation succeeds. The button text
        // is generic: UIA caches the HWND name from construction, so the
        // feature name lives in the tooltip, the progress text, and the
        // error dialog instead.
        btnPrepareBackend.Visible = canMutate && uiFlags.RequestedBackend.Length > 0;
        noteLabel.Visible = !recoveryLabel.Visible;
    }

    // The user-requested recovery: invoke the native recover-standard command
    // with the same progress/friendly-error discipline as transitions. When
    // the native tool requires confirmation (recovery would complete an
    // Unpacked finalization and delete remaining volumes), ask explicitly and
    // retry with --yes. Recovery is never bypassed and journals are never
    // deleted by the launcher itself.
    static void StartRecovery(bool yes)
    {
        Dictionary<string, object> fields = new Dictionary<string, object>();
        fields["selected"] = uiObserved;
        string opId = BeginOperation(uiRoot, "recovery", fields);
        RunOperation(StateText("recovering"), delegate()
        {
            return RunNativeRecover(uiRoot, yes);
        }, delegate(NativeResult result)
        {
            if (result.ExitCode == 0)
            {
                EndOperation(uiRoot, opId, true, "recovery complete");
                LauncherFlags flags = NoteTransitionResult(uiRoot, null);
                NoteReady();
                RefreshStateAndConfigure(flags);
                return;
            }
            if (!yes && (result.StdOut + result.StdErr).IndexOf("CONFIRMATION_REQUIRED", StringComparison.Ordinal) >= 0
                && ConfirmRecovery())
            {
                EndOperation(uiRoot, opId, false, "recovery needs confirmation");
                StartRecovery(true);
                return;
            }
            EndOperation(uiRoot, opId, false, "recovery failed");
            DialogResult answer = ShowErrorDialog(StateText("recover_failed"), ErrorDetails(result, null));
            if (answer == DialogResult.Abort) mainForm.Close();
        });
    }

    static bool ConfirmRecovery()
    {
        DialogResult answer = MessageBox.Show(StateText("recover_confirm_body"), StateText("recover_confirm_title"),
            MessageBoxButtons.YesNo, MessageBoxIcon.Warning, MessageBoxDefaultButton.Button2);
        return answer == DialogResult.Yes;
    }

    // The explicit, user-requested backend preparation for the lazy packed state: an
    // additive fixed-feature native materialization with the standard
    // progress/friendly-error discipline. Never automatic, never in the
    // background; the launcher-sighted request clears only on success.
    static void StartEnsureBackend(string feature)
    {
        Dictionary<string, object> fields = new Dictionary<string, object>();
        fields["feature"] = feature;
        fields["selected"] = uiObserved;
        string opId = BeginOperation(uiRoot, "ensure-backend", fields);
        RunOperation(StateText("preparing_backend").Replace("{0}", BackendDisplay(feature)), delegate()
        {
            return RunNativeEnsureBackend(uiRoot, feature);
        }, delegate(NativeResult result)
        {
            if (result.ExitCode == 0)
            {
                EndOperation(uiRoot, opId, true, "backend preparation complete");
                LauncherFlags flags = NoteBackendResult(uiRoot, feature, true);
                NoteReady();
                RefreshStateAndConfigure(flags);
                return;
            }
            EndOperation(uiRoot, opId, false, "backend preparation failed");
            LauncherFlags flagsAfter = NoteBackendResult(uiRoot, feature, false);
            RefreshStateAndConfigure(flagsAfter);
            DialogResult answer = ShowErrorDialog(StateText("backend_prepare_failed"), ErrorDetails(result, null));
            if (answer == DialogResult.Abort) mainForm.Close();
        });
    }

    // Retry integration: after a failed transition, Retry first performs the
    // pending recovery when the native tool reports one; otherwise Retry
    // simply returns to the main window as before.
    static bool RecoveryPendingNow()
    {
        NativeResult probe = RunNativeStatus(uiRoot, false);
        return StatusRecoveryPending(ReadStatusInfo(probe.StdOut));
    }

    // Starts a user-requested transition (from the Development Installation
    // state item or the packed Ready first-run modal) and returns to the main
    // window afterwards; the app is never auto-launched.
    static void StartTransition(string target)
    {
        Dictionary<string, object> fields = new Dictionary<string, object>();
        fields["target"] = target;
        fields["selected"] = uiObserved;
        string opId = BeginOperation(uiRoot, "transition", fields);
        string progressText = StateText("transitioning");
        RunOperation(progressText, delegate()
        {
            return RunCliMutation(uiRoot, target, TargetNeedsConfirmation(uiObserved, target));
        }, delegate(NativeResult result)
        {
            if (result.ExitCode == 0)
            {
                EndOperation(uiRoot, opId, true, "transition complete");
                LauncherFlags flags = NoteTransitionResult(uiRoot, target);
                NoteReady();
                RefreshStateAndConfigure(flags);
                return;
            }
            EndOperation(uiRoot, opId, false, "transition failed");
            DialogResult answer = ShowErrorDialog(StateText("transition_failed"), ErrorDetails(result, null));
            if (answer == DialogResult.Abort) mainForm.Close();
            else if (answer == DialogResult.Retry && RecoveryPendingNow()) StartRecovery(false);
        });
    }

    // The packed Ready first-run flow: Continue performs the selected preparation
    // and returns to the main window; Cancel exits without mutation; a failure
    // offers retry (back to the choice) or exit. No auto-launch ever.
    static void ShowReadyFlow()
    {
        string target;
        if (ShowReadyDialog(out target) != DialogResult.OK)
        {
            mainForm.Close();
            return;
        }
        Dictionary<string, object> fields = new Dictionary<string, object>();
        fields["target"] = target;
        fields["selected"] = "ready";
        string opId = BeginOperation(uiRoot, "transition", fields);
        RunOperation(StateText("preparing"), delegate()
        {
            // The Ready self-target (cache prepare) is non-destructive and
            // gets no --yes; Full installation and Development restore do
            // not need one from Ready either.
            return RunCliMutation(uiRoot, target, TargetNeedsConfirmation("ready", target));
        }, delegate(NativeResult result)
        {
            if (result.ExitCode == 0)
            {
                EndOperation(uiRoot, opId, true, "preparation complete");
                LauncherFlags flags = NoteTransitionResult(uiRoot, target);
                NoteReady();
                RefreshStateAndConfigure(flags);
                return;
            }
            EndOperation(uiRoot, opId, false, "preparation failed");
            DialogResult answer = ShowErrorDialog(StateText("prepare_failed"), ErrorDetails(result, null));
            if (answer == DialogResult.Abort) mainForm.Close();
            else if (answer == DialogResult.Retry && RecoveryPendingNow()) StartRecovery(false);
            else ShowReadyFlow();
        });
    }

    static void RepairCacheFromMaintenance()
    {
        Dictionary<string, object> fields = new Dictionary<string, object>();
        fields["selected"] = uiObserved;
        string opId = BeginOperation(uiRoot, "repair", fields);
        RunOperation(StateText("restore_progress"), delegate()
        {
            return RunNativeTransition(uiRoot, "ready", false);
        }, delegate(NativeResult result)
        {
            if (result.ExitCode == 0)
            {
                EndOperation(uiRoot, opId, true, "repair complete");
                LauncherFlags flags = NoteTransitionResult(uiRoot, "ready");
                NoteReady();
                RefreshStateAndConfigure(flags);
                return;
            }
            EndOperation(uiRoot, opId, false, "repair failed");
            DialogResult answer = ShowErrorDialog(StateText("repair_failed"), ErrorDetails(result, null));
            if (answer == DialogResult.Abort) mainForm.Close();
        });
    }

    // State-aware Launch / Launch with debug. A launchable Ready state
    // starts from the verified prepared cache; an unprepared
    // one offers the explicit first-run choice (while native first_run is
    // still set) or fails without mutation. Nothing prepares or repairs in
    // the background.
    static void LaunchWithState(bool debug)
    {
        Dictionary<string, object> launchFields = new Dictionary<string, object>();
        launchFields["debug"] = debug;
        launchFields["selected"] = uiObserved;
        string opId = BeginOperation(uiRoot, "launch", launchFields);
        try
        {
            string tool;
            if (ResolveStateTool(uiRoot, out tool) == StateToolMode.Unavailable)
            {
                EndOperation(uiRoot, opId, true, "started portable-root");
                StartProgram(uiRoot, debug, mainForm);
                return;
            }
            NativeResult probe = RunNativeStatus(uiRoot, false);
            StatusInfo status = ReadStatusInfo(probe.StdOut);
            // A launchable Ready state (including legacy raw-Hybrid
            // folders reported as ready) runs from the verified cache. A
            // Stage-2 lazy marker selects the indexed-ZIP launch; the Stage 1
            // lazy base keeps the exact full-cache layout, so everything else
            // uses the cached-source launch — never a silent reroute into the
            // indexed-ZIP launch for a foreign marker.
            if (status != null && status.Observed == "ready" && status.CanLaunch == true)
            {
                LaunchCommand command = null;
                string lazyRoot = (status.CacheMode ?? "full") == "lazy"
                    ? ResolveLazyPayload(uiRoot, status.GenerationId) : null;
                if (lazyRoot != null)
                {
                    command = BuildLazyLaunch(uiRoot, lazyRoot, debug, false);
                }
                else
                {
                    string payload = ResolveCachedPayload(uiRoot, status.GenerationId);
                    if (payload != null) command = BuildCachedLaunch(uiRoot, payload, debug, false);
                }
                if (command != null && StartResolvedProgram(command, debug, mainForm))
                {
                    EndOperation(uiRoot, opId, true, "started compact-cache");
                    return;
                }
                EndOperation(uiRoot, opId, false, "prepared cache unavailable");
                ShowErrorDialog(StateText("cannot_start") + " " + StateText("cache_unavailable"),
                    ErrorDetails(probe, status));
                return;
            }
            if (status != null && status.Observed == "ready")
            {
                // The preparation choice belongs to the explicit first-run
                // decision: native first_run owns it (the launcher flag only
                // accelerates startup); a packed copy that is not launchable
                // and no longer first-run cannot start and gets no modal.
                LauncherFlags flags = ReadLauncherFlags(uiRoot);
                bool firstRun = status.FirstRun ?? (flags != null ? flags.FirstRunReady : true);
                if (firstRun)
                {
                    EndOperation(uiRoot, opId, true, "preparation choice shown");
                    ShowReadyFlow();
                    return;
                }
                EndOperation(uiRoot, opId, false, "compact installation not prepared");
                ShowErrorDialog(StateText("cannot_start"), ErrorDetails(probe, status));
                return;
            }
            if (status != null && status.Observed != null && status.CanLaunch != true
                && !FinalizedUnpackedFallback(uiRoot, status))
            {
                EndOperation(uiRoot, opId, false, "not launchable");
                ShowErrorDialog(StateText("cannot_start"), ErrorDetails(probe, status));
                return;
            }
            EndOperation(uiRoot, opId, true, "started portable-root");
            StartProgram(uiRoot, debug, mainForm);
        }
        catch (Exception ex)
        {
            LogException(uiRoot, opId, ex);
            EndOperation(uiRoot, opId, false, "exception");
            throw;
        }
    }

    // A missing speech backend fails fast at discovery, so a short grace
    // window catches it; normal long-running applications just outlive it.
    const int LaunchGraceMs = 6000;
    static bool launchFailureHandled;

    // Find the most recent backend_request diagnostic record the app/runtime
    // wrote for this launch (shared portable.log, matched by operation id).
    static string ReadBackendRequest(string root, string operationId)
    {
        try
        {
            string path = LogPath(root);
            if (!File.Exists(path)) return "";
            string[] lines = File.ReadAllLines(path);
            for (int i = lines.Length - 1; i >= 0 && i >= lines.Length - 400; i--)
            {
                string line = lines[i].Trim();
                if (line.Length == 0) continue;
                Dictionary<string, object> record;
                try
                {
                    record = new JavaScriptSerializer().DeserializeObject(line) as Dictionary<string, object>;
                }
                catch { continue; }
                if (record == null || JsonString(record, "event") != "backend_request") continue;
                string op = JsonString(record, "operation_id") ?? "";
                if (operationId != null && op.Length > 0 && op != operationId) continue;
                object data;
                string feature = "";
                if (record.TryGetValue("data", out data) && data is Dictionary<string, object>)
                    feature = JsonString((Dictionary<string, object>)data, "feature") ?? "";
                return feature;
            }
        }
        catch { }
        return "";
    }

    static void CloseForm(Form form)
    {
        try
        {
            if (form.IsDisposed) return;
            form.BeginInvoke(new MethodInvoker(delegate()
            {
                try { form.Close(); } catch { }
            }));
        }
        catch { }
    }

    // Hide the launcher while the app starts; if it dies inside the grace
    // window with a backend_request diagnostic, come back with the friendly
    // error and Retry routing into explicit backend preparation. Otherwise
    // close normally (identical to the legacy immediate-close behavior).
    static void WatchLaunchFailure(Form form, bool debug)
    {
        Process process = startedProc;
        string operationId = currentOperationId;
        launchFailureHandled = false;
        try { form.Visible = false; }
        catch { }
        ThreadPool.QueueUserWorkItem(delegate(object state)
        {
            bool exited = process.WaitForExit(LaunchGraceMs);
            if (!exited || process.ExitCode == 0)
            {
                CloseForm(form);
                return;
            }
            string feature = ReadBackendRequest(uiRoot ?? "", operationId);
            try
            {
                if (form.IsDisposed) return;
                form.BeginInvoke(new MethodInvoker(delegate()
                {
                    launchFailureHandled = true;
                    if (feature.Length > 0)
                    {
                        try { form.Visible = true; }
                        catch { }
                        string friendly = StateText("cannot_start") + "\n"
                            + StateText("backend_missing").Replace("{0}", BackendDisplay(feature));
                        DialogResult answer = ShowErrorDialog(friendly, null);
                        if (answer == DialogResult.Retry) StartEnsureBackend(feature);
                        else if (answer == DialogResult.Abort) form.Close();
                        return;
                    }
                    if (!debug)
                    {
                        string crash = (T[25] == null || T[25].Length == 0) ? "Launch error (code {0})." : T[25];
                        MessageBox.Show(crash.Replace("{0}", process.ExitCode.ToString()), "PuriPuly Heart",
                            MessageBoxButtons.OK, MessageBoxIcon.Error);
                    }
                    form.Close();
                }));
            }
            catch { }
        });
    }

    static bool StartResolvedProgram(LaunchCommand command, bool debug, Form form)
    {
        ProcessStartInfo psi = new ProcessStartInfo();
        psi.FileName = command.Python;
        psi.WorkingDirectory = command.WorkingDirectory;
        psi.UseShellExecute = false;
        psi.CreateNoWindow = !debug;
        psi.Arguments = command.Arguments;
        try
        {
            psi.EnvironmentVariables[OperationIdEnv] = currentOperationId ?? NewOperationId();
        }
        catch { }
        try
        {
            startedProc = Process.Start(psi);
            startedDebug = debug;
        }
        catch (Exception ex)
        {
            MessageBox.Show(ex.Message, T[21], MessageBoxButtons.OK, MessageBoxIcon.Error);
            return false;
        }
        WatchLaunchFailure(form, debug);
        return true;
    }

    static void StartProgram(string root, bool debug, Form form)
    {
        string python = Path.Combine(root, "runtime", "python", debug ? "python.exe" : "pythonw.exe");
        if (!File.Exists(python))
        {
            MessageBox.Show(T[20] + " " + python, "PuriPuly Heart", MessageBoxButtons.OK, MessageBoxIcon.Error);
            return;
        }

        ProcessStartInfo psi = new ProcessStartInfo();
        psi.FileName = python;
        psi.WorkingDirectory = root;
        psi.UseShellExecute = false;
        psi.CreateNoWindow = !debug;
        psi.Arguments = debug ? "-m puripuly_heart.main --debug-ui-preview" : "-m puripuly_heart.main";
        try
        {
            psi.EnvironmentVariables[OperationIdEnv] = currentOperationId ?? NewOperationId();
        }
        catch { }

        try
        {
            startedProc = Process.Start(psi);
            startedDebug = debug;
        }
        catch (Exception ex)
        {
            MessageBox.Show(ex.Message, T[21], MessageBoxButtons.OK, MessageBoxIcon.Error);
            return;
        }

        WatchLaunchFailure(form, debug);
    }

    static void ShowResult(int errors)
    {
        string msg = errors == 0 ? T[18] : T[19] + " " + errors + "\n\n" + T[26];
        MessageBox.Show(msg, "PuriPuly Heart", MessageBoxButtons.OK, MessageBoxIcon.Information);
    }

    static int DeleteDataUserContents(string root)
    {
        int errors = 0;
        string dir = Path.Combine(root, "var", "data_user");
        try
        {
            if (Directory.Exists(dir))
            {
                foreach (string f in Directory.GetFiles(dir, "*", SearchOption.TopDirectoryOnly))
                {
                    try { File.SetAttributes(f, FileAttributes.Normal); File.Delete(f); }
                    catch { errors++; }
                }
                foreach (string d in Directory.GetDirectories(dir, "*", SearchOption.TopDirectoryOnly))
                {
                    try { Directory.Delete(d, true); }
                    catch { errors++; }
                }
            }
        }
        catch { errors++; }
        return errors;
    }

    static int DeletePythonCache(string root)
    {
        int errors = 0;
        try
        {
            foreach (string d in Directory.GetDirectories(root, "__pycache__", SearchOption.AllDirectories))
            {
                try { Directory.Delete(d, true); }
                catch { errors++; }
            }
        }
        catch { errors++; }
        return errors;
    }

    static int DeleteCacheContents(string root)
    {
        int errors = 0;
        string dir = Path.Combine(root, "var", "cache");
        try
        {
            if (Directory.Exists(dir))
            {
                foreach (string f in Directory.GetFiles(dir, "*", SearchOption.TopDirectoryOnly))
                {
                    try { File.SetAttributes(f, FileAttributes.Normal); File.Delete(f); }
                    catch { errors++; }
                }
                foreach (string d in Directory.GetDirectories(dir, "*", SearchOption.TopDirectoryOnly))
                {
                    try { Directory.Delete(d, true); }
                    catch { errors++; }
                }
            }
        }
        catch { errors++; }
        return errors;
    }

    static string ReadAppVersion(string root)
    {
        try
        {
            string path = Path.Combine(root, "pyproject.toml");
            foreach (string line in File.ReadAllLines(path))
            {
                string t = line.Trim();
                if (t.StartsWith("version ="))
                {
                    int q1 = t.IndexOf('"');
                    int q2 = t.LastIndexOf('"');
                    if (q1 >= 0 && q2 > q1) return t.Substring(q1 + 1, q2 - q1 - 1);
                }
            }
        }
        catch { }
        return "?";
    }

    [STAThread]
    static void Main(string[] args)
    {
        string root = Path.GetDirectoryName(Assembly.GetExecutingAssembly().Location);
        if (args.Length > 0)
        {
            Environment.ExitCode = RunCli(root, args);
            return;
        }
        bool createdNew;
        using (Mutex mutex = new Mutex(true, LauncherMutexName(root), out createdNew))
        {
        if (!createdNew) return;
        AppContext.SetSwitch("Switch.System.IO.UseLegacyPathHandling", false);
        AppContext.SetSwitch("Switch.System.IO.BlockLongPaths", false);
        Environment.SetEnvironmentVariable("UV_PROJECT_ENVIRONMENT", Path.Combine(root, "runtime", ".venv"));
        T = Tr();
        InitColors(IsDarkTheme());
        Application.EnableVisualStyles();
        Application.SetCompatibleTextRenderingDefault(false);

        uiRoot = root;
        pendingLauncherStart = "gui";
        ToolTip tip = new ToolTip();

        mainForm = new Form();
        mainForm.Text = "PuriPuly Heart";
        mainForm.FormBorderStyle = FormBorderStyle.FixedDialog;
        mainForm.StartPosition = FormStartPosition.CenterScreen;
        mainForm.Size = new Size(400, 470);
        mainForm.BackColor = BG;
        mainForm.MaximizeBox = false;
        mainForm.MinimizeBox = false;
        mainForm.AutoScaleMode = AutoScaleMode.Font;

        Label titleLabel = new Label();
        titleLabel.Text = "♥  PuriPuly Heart";
        titleLabel.Font = new Font("Segoe UI", 18, FontStyle.Bold);
        titleLabel.ForeColor = ACCENT_PINK;
        titleLabel.AutoSize = false;
        titleLabel.Size = new Size(380, 36);
        titleLabel.Location = new Point(10, 10);
        titleLabel.TextAlign = ContentAlignment.MiddleCenter;

        Label versionLabel = new Label();
        versionLabel.Text = "app v?  ·  launcher v" + LauncherVersion;
        versionLabel.Font = new Font("Segoe UI", 9);
        versionLabel.ForeColor = FG3;
        versionLabel.AutoSize = false;
        versionLabel.Size = new Size(380, 18);
        versionLabel.Location = new Point(10, 46);
        versionLabel.TextAlign = ContentAlignment.MiddleCenter;

        Label sep = new Label();
        sep.AutoSize = false;
        sep.Size = new Size(360, 1);
        sep.Location = new Point(20, 70);
        sep.BackColor = FG3;

        Label pythonLabel = new Label();
        pythonLabel.Text = "Python: portable";
        pythonLabel.Font = new Font("Segoe UI", 9);
        pythonLabel.ForeColor = FG3;
        pythonLabel.AutoSize = false;
        pythonLabel.Size = new Size(380, 18);
        pythonLabel.Location = new Point(10, 72);
        pythonLabel.TextAlign = ContentAlignment.MiddleCenter;

        int btnW = 360, btnH = 38, btnGap = 6;

        mainPanel = new Panel();
        mainPanel.Size = new Size(btnW, 312);
        mainPanel.Location = new Point(20, 112);
        mainPanel.BackColor = BG;

        btnLaunch = new Button();
        btnLaunch.Text = "▶  " + T[1];
        btnLaunch.Font = new Font("Segoe UI", 13, FontStyle.Bold);
        btnLaunch.Size = new Size(btnW, 44);
        btnLaunch.Location = new Point(0, 0);
        btnLaunch.FlatStyle = FlatStyle.Flat;
        btnLaunch.BackColor = BG3;
        btnLaunch.ForeColor = ACCENT_GREEN;
        btnLaunch.TextAlign = ContentAlignment.MiddleCenter;
        btnLaunch.FlatAppearance.BorderColor = ACCENT_GREEN;
        btnLaunch.Click += delegate(object sender, EventArgs e) { LaunchWithState(false); };
        tip.SetToolTip(btnLaunch, T[8]);

        btnDebug = new Button();
        btnDebug.Text = "⚡  " + T[2];
        btnDebug.Font = new Font("Segoe UI", 11);
        btnDebug.Size = new Size(btnW, btnH);
        btnDebug.Location = new Point(0, 50);
        btnDebug.FlatStyle = FlatStyle.Flat;
        btnDebug.BackColor = BG3;
        btnDebug.ForeColor = Color.FromArgb(255, 180, 80);
        btnDebug.TextAlign = ContentAlignment.MiddleLeft;
        btnDebug.FlatAppearance.BorderColor = Color.FromArgb(255, 180, 80);
        btnDebug.Click += delegate(object sender, EventArgs e) { LaunchWithState(true); };
        tip.SetToolTip(btnDebug, T[9]);

        btnMaint = new Button();
        btnMaint.Text = "⚙  " + T[3];
        btnMaint.Font = new Font("Segoe UI", 11);
        btnMaint.Size = new Size(btnW, btnH);
        btnMaint.Location = new Point(0, 50 + btnH + btnGap);
        btnMaint.FlatStyle = FlatStyle.Flat;
        btnMaint.BackColor = BG3;
        btnMaint.ForeColor = ACCENT_BLUE;
        btnMaint.TextAlign = ContentAlignment.MiddleLeft;
        btnMaint.FlatAppearance.BorderColor = ACCENT_BLUE;
        tip.SetToolTip(btnMaint, T[10]);

        btnExit = new Button();
        btnExit.Text = "✕  " + T[4];
        btnExit.Font = new Font("Segoe UI", 11);
        btnExit.Size = new Size(btnW, btnH);
        btnExit.Location = new Point(0, 50 + (btnH + btnGap) * 2);
        btnExit.FlatStyle = FlatStyle.Flat;
        btnExit.BackColor = BG3;
        btnExit.ForeColor = ACCENT_RED;
        btnExit.TextAlign = ContentAlignment.MiddleLeft;
        btnExit.FlatAppearance.BorderColor = ACCENT_RED;
        btnExit.Click += delegate(object sender, EventArgs e) { mainForm.Close(); };
        tip.SetToolTip(btnExit, T[11]);

        // The separate Installation state item: visible only in the
        // Development environment (hint-based), it opens the transition
        // choices on request instead of occupying the main window.
        btnState = new Button();
        btnState.Text = "▤  " + StateText("section_state");
        btnState.Font = new Font("Segoe UI", 11);
        btnState.Size = new Size(btnW, btnH);
        btnState.Location = new Point(0, 50 + (btnH + btnGap) * 3);
        btnState.FlatStyle = FlatStyle.Flat;
        btnState.BackColor = BG3;
        btnState.ForeColor = FG;
        btnState.TextAlign = ContentAlignment.MiddleLeft;
        btnState.FlatAppearance.BorderColor = FG3;
        btnState.Visible = false;
        btnState.Click += delegate(object sender, EventArgs e) { OpenInstallationState(); };
        tip.SetToolTip(btnState, StateText("tip_section_state"));

        noteLabel = new Label();
        noteLabel.Text = "";
        noteLabel.Font = new Font("Segoe UI", 9);
        noteLabel.ForeColor = FG2;
        noteLabel.AutoSize = false;
        noteLabel.Size = new Size(btnW, 40);
        noteLabel.Location = new Point(0, 50 + (btnH + btnGap) * 4 + 8);

        // Calm, non-modal recovery notice and action, shown only while a native
        // recovery is actually pending. It never blocks an ordinary or cached
        // launch; the Installation state and maintenance controls stay as-is.
        recoveryLabel = new Label();
        recoveryLabel.Text = StateText("recovery_warning");
        recoveryLabel.Font = new Font("Segoe UI", 9);
        recoveryLabel.ForeColor = ACCENT_YELLOW;
        recoveryLabel.AutoSize = false;
        recoveryLabel.Size = new Size(btnW, 18);
        recoveryLabel.Location = new Point(0, 50 + (btnH + btnGap) * 4 + 8);
        recoveryLabel.Visible = false;

        btnRecover = new Button();
        btnRecover.Text = "▲  " + StateText("recover_now");
        btnRecover.Font = new Font("Segoe UI", 11);
        btnRecover.Size = new Size(btnW, btnH);
        btnRecover.Location = new Point(0, 50 + (btnH + btnGap) * 4 + 8 + 22);
        btnRecover.FlatStyle = FlatStyle.Flat;
        btnRecover.BackColor = BG3;
        btnRecover.ForeColor = ACCENT_YELLOW;
        btnRecover.TextAlign = ContentAlignment.MiddleLeft;
        btnRecover.FlatAppearance.BorderColor = ACCENT_YELLOW;
        btnRecover.Visible = false;
        btnRecover.Click += delegate(object sender, EventArgs e) { StartRecovery(false); };
        tip.SetToolTip(btnRecover, StateText("tip_recover_now"));

        mainPanel.Controls.Add(btnLaunch);
        mainPanel.Controls.Add(btnDebug);
        mainPanel.Controls.Add(btnMaint);
        mainPanel.Controls.Add(btnExit);
        mainPanel.Controls.Add(btnState);
        mainPanel.Controls.Add(noteLabel);
        mainPanel.Controls.Add(recoveryLabel);
        mainPanel.Controls.Add(btnRecover);

        maintPanel = new Panel();
        maintPanel.Size = new Size(btnW, 270);
        maintPanel.Location = new Point(20, 112);
        maintPanel.BackColor = BG;
        maintPanel.Visible = false;

        btnCleanData = new Button();
        btnCleanData.Text = "✕  " + T[6];
        btnCleanData.Font = new Font("Segoe UI", 11);
        btnCleanData.Size = new Size(btnW, btnH);
        btnCleanData.Location = new Point(0, 0);
        btnCleanData.FlatStyle = FlatStyle.Flat;
        btnCleanData.BackColor = BG3;
        btnCleanData.ForeColor = ACCENT_RED;
        btnCleanData.TextAlign = ContentAlignment.MiddleLeft;
        btnCleanData.FlatAppearance.BorderColor = ACCENT_RED;
        btnCleanData.Click += delegate(object sender, EventArgs e)
        {
            DialogResult r = MessageBox.Show(T[15], T[17], MessageBoxButtons.YesNo, MessageBoxIcon.Warning);
            if (r == DialogResult.Yes) ShowResult(DeleteDataUserContents(root));
        };
        tip.SetToolTip(btnCleanData, T[12]);

        btnCleanPyCache = new Button();
        btnCleanPyCache.Text = "✕  " + T[7];
        btnCleanPyCache.Font = new Font("Segoe UI", 11);
        btnCleanPyCache.Size = new Size(btnW, btnH);
        btnCleanPyCache.Location = new Point(0, btnH + btnGap);
        btnCleanPyCache.FlatStyle = FlatStyle.Flat;
        btnCleanPyCache.BackColor = BG3;
        btnCleanPyCache.ForeColor = ACCENT_YELLOW;
        btnCleanPyCache.TextAlign = ContentAlignment.MiddleLeft;
        btnCleanPyCache.FlatAppearance.BorderColor = ACCENT_YELLOW;
        btnCleanPyCache.Click += delegate(object sender, EventArgs e)
        {
            DialogResult r = MessageBox.Show(T[16], T[17], MessageBoxButtons.YesNo, MessageBoxIcon.Warning);
            if (r == DialogResult.Yes) ShowResult(DeletePythonCache(root));
        };
        tip.SetToolTip(btnCleanPyCache, T[13]);

        btnCleanCacheFolder = new Button();
        btnCleanCacheFolder.Text = "✕  " + T[22];
        btnCleanCacheFolder.Font = new Font("Segoe UI", 11);
        btnCleanCacheFolder.Size = new Size(btnW, btnH);
        btnCleanCacheFolder.Location = new Point(0, (btnH + btnGap) * 2);
        btnCleanCacheFolder.FlatStyle = FlatStyle.Flat;
        btnCleanCacheFolder.BackColor = BG3;
        btnCleanCacheFolder.ForeColor = Color.FromArgb(255, 180, 80);
        btnCleanCacheFolder.TextAlign = ContentAlignment.MiddleLeft;
        btnCleanCacheFolder.FlatAppearance.BorderColor = Color.FromArgb(255, 180, 80);
        btnCleanCacheFolder.Click += delegate(object sender, EventArgs e)
        {
            DialogResult r = MessageBox.Show(T[24], T[17], MessageBoxButtons.YesNo, MessageBoxIcon.Warning);
            if (r == DialogResult.Yes) ShowResult(DeleteCacheContents(root));
        };
        tip.SetToolTip(btnCleanCacheFolder, T[23]);

        // The prepared-Ready cache repair (Ready self-target; valid
        // cache is left untouched by the tool. Full installations keep no
        // state controls at all.
        btnRestoreCache = new Button();
        btnRestoreCache.Text = "↻  " + StateText("restore_cache");
        btnRestoreCache.Font = new Font("Segoe UI", 10);
        btnRestoreCache.Size = new Size(176, btnH);
        btnRestoreCache.Location = new Point(0, (btnH + btnGap) * 3);
        btnRestoreCache.FlatStyle = FlatStyle.Flat;
        btnRestoreCache.BackColor = BG3;
        btnRestoreCache.ForeColor = ACCENT_BLUE;
        btnRestoreCache.TextAlign = ContentAlignment.MiddleLeft;
        btnRestoreCache.FlatAppearance.BorderColor = ACCENT_BLUE;
        btnRestoreCache.Visible = false;
        btnRestoreCache.Click += delegate(object sender, EventArgs e)
        {
            ShowMaintenanceReturn();
            RepairCacheFromMaintenance();
        };
        tip.SetToolTip(btnRestoreCache, StateText("tip_restore_cache"));

        // Lazy packed-state backend preparation, shown only after the app first
        // reported a missing feature (on-demand; never proactive).
        btnPrepareBackend = new Button();
        btnPrepareBackend.Text = "▲  " + StateText("prepare_backend_generic");
        btnPrepareBackend.Font = new Font("Segoe UI", 10);
        btnPrepareBackend.Size = new Size(360, btnH);
        btnPrepareBackend.Location = new Point(0, (btnH + btnGap) * 4);
        btnPrepareBackend.FlatStyle = FlatStyle.Flat;
        btnPrepareBackend.BackColor = BG3;
        btnPrepareBackend.ForeColor = ACCENT_YELLOW;
        btnPrepareBackend.TextAlign = ContentAlignment.MiddleLeft;
        btnPrepareBackend.FlatAppearance.BorderColor = ACCENT_YELLOW;
        btnPrepareBackend.Visible = false;
        btnPrepareBackend.Click += delegate(object sender, EventArgs e)
        {
            ShowMaintenanceReturn();
            if (uiFlags != null && KnownBackendFeature(uiFlags.RequestedBackend))
                StartEnsureBackend(uiFlags.RequestedBackend);
        };
        tip.SetToolTip(btnPrepareBackend, StateText("tip_prepare_backend_generic"));

        btnBack = new Button();
        btnBack.Text = "◀  " + T[5];
        btnBack.Font = new Font("Segoe UI", 11);
        btnBack.Size = new Size(176, btnH);
        btnBack.Location = new Point(184, (btnH + btnGap) * 3);
        btnBack.FlatStyle = FlatStyle.Flat;
        btnBack.BackColor = BG3;
        btnBack.ForeColor = ACCENT_BLUE;
        btnBack.TextAlign = ContentAlignment.MiddleLeft;
        btnBack.FlatAppearance.BorderColor = ACCENT_BLUE;
        btnBack.Click += delegate(object sender, EventArgs e) { ShowMainPanel(); };
        tip.SetToolTip(btnBack, T[14]);

        maintPanel.Controls.Add(btnCleanData);
        maintPanel.Controls.Add(btnCleanPyCache);
        maintPanel.Controls.Add(btnCleanCacheFolder);
        maintPanel.Controls.Add(btnRestoreCache);
        maintPanel.Controls.Add(btnBack);
        maintPanel.Controls.Add(btnPrepareBackend);

        progressPanel = new Panel();
        progressPanel.Size = new Size(btnW, 270);
        progressPanel.Location = new Point(20, 112);
        progressPanel.BackColor = BG;
        progressPanel.Visible = false;

        progressLabel = new Label();
        progressLabel.Text = StateText("preparing");
        progressLabel.Font = new Font("Segoe UI", 11, FontStyle.Bold);
        progressLabel.ForeColor = FG;
        progressLabel.AutoSize = false;
        progressLabel.Size = new Size(btnW, 24);
        progressLabel.Location = new Point(0, 60);
        progressLabel.TextAlign = ContentAlignment.MiddleCenter;

        progressBar = new ProgressBar();
        progressBar.Size = new Size(btnW - 40, 22);
        progressBar.Location = new Point(20, 92);
        progressBar.Style = ProgressBarStyle.Marquee;

        progressDetail = new Label();
        progressDetail.Text = StateText("preparing_detail");
        progressDetail.Font = new Font("Segoe UI", 9);
        progressDetail.ForeColor = FG3;
        progressDetail.AutoSize = false;
        progressDetail.Size = new Size(btnW, 40);
        progressDetail.Location = new Point(0, 122);
        progressDetail.TextAlign = ContentAlignment.MiddleCenter;

        progressPanel.Controls.Add(progressLabel);
        progressPanel.Controls.Add(progressBar);
        progressPanel.Controls.Add(progressDetail);

        btnMaint.Click += delegate(object sender, EventArgs e) { ShowMaintenancePanel(); };

        mainForm.Controls.Add(titleLabel);
        mainForm.Controls.Add(versionLabel);
        mainForm.Controls.Add(sep);
        mainForm.Controls.Add(pythonLabel);
        mainForm.Controls.Add(mainPanel);
        mainForm.Controls.Add(maintPanel);
        mainForm.Controls.Add(progressPanel);
        ShowMainPanel();

        mainForm.Shown += delegate(object sender, EventArgs e)
        {
            ThreadPool.QueueUserWorkItem(delegate(object state)
            {
                // Cheap file read only: no interpreter or state-tool process
                // is spawned on main-window startup.
                string av = ReadAppVersion(root);
                try
                {
                    mainForm.BeginInvoke(new MethodInvoker(delegate()
                    {
                        versionLabel.Text = "app v" + av + "  ·  launcher v" + LauncherVersion;
                    }));
                }
                catch { }
            });
            // Cheap startup: consume the launcher flags and probe the native
            // tool only when flags are absent (one-time seeding), when the
            // first-run flag claims an unprepared Ready state, or
            // when a recovery is marked pending (physical confirmation before
            // showing the notice) — never on an ordinary start. Whenever a
            // probe does run, the flags are rewritten from the native truth;
            // that is the careful invalidation: a stale claim the physical
            // state disagrees with is cleared instead of honored.
            string tool;
            if (FindNativeTool(root, out tool))
            {
                ThreadPool.QueueUserWorkItem(delegate(object state)
                {
                    LauncherFlags flags = ReadLauncherFlags(root);
                    StatusInfo status = null;
                    if (flags == null || flags.FirstRunReady || flags.RecoveryPending)
                        status = ReadStatusInfo(RunNativeStatus(root, false).StdOut);
                    LauncherFlags refreshed = FlagsFromStatus(status);
                    if (refreshed != null)
                    {
                        if (flags != null && refreshed.RequestedBackend.Length == 0)
                            refreshed.RequestedBackend = flags.RequestedBackend;
                        flags = refreshed;
                        WriteLauncherFlags(root, flags);
                    }
                    try
                    {
                        if (mainForm.IsDisposed) return;
                        mainForm.BeginInvoke(new MethodInvoker(delegate()
                        {
                            uiFlags = flags;
                            RefreshStateAndConfigure(null);
                            string ignored;
                            bool canMutate = ResolveStateTool(root, out ignored) != StateToolMode.Unavailable;
                            if (canMutate && flags != null && flags.FirstRunReady)
                                ShowReadyFlow();
                        }));
                    }
                    catch { }
                });
            }
        };

        Application.Run(mainForm);

        if (startedProc != null)
        {
            try
            {
                // The launch watch already surfaced backend failures with the
                // friendly Retry routing; never double-report here.
                if (!launchFailureHandled && !startedDebug)
                {
                    if (startedProc.WaitForExit(4000) && startedProc.ExitCode != 0)
                    {
                        string crash = (T[25] == null || T[25].Length == 0) ? "Launch error (code {0})." : T[25];
                        MessageBox.Show(crash.Replace("{0}", startedProc.ExitCode.ToString()), "PuriPuly Heart", MessageBoxButtons.OK, MessageBoxIcon.Error);
                    }
                }
                startedProc.Dispose();
            }
            catch { }
        }
        }
    }

    static void ShowMaintenanceReturn()
    {
        // Operations always end back on the main window.
        ShowMainPanel();
    }
}
