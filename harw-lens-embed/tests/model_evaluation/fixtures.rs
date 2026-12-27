//! Handwritten synthetic evidence only. EN, DE, JA in that order.
use super::{Case, Document, Family, Language, Split};

type Text = [&'static str; 3];
struct Scenario {
    questions: [Text; 4],
    passages: [Text; 4],
}

// The fourth question is deliberately unanswerable. Passage four is a hard negative.
const SCENARIOS: [Scenario; 5] = [
    Scenario {
        questions: [
            ["Which operation totals each customer's payments?", "Wie summiere ich die Zahlungen je Kunde?", "顧客ごとの支払額を合計する操作は？"],
            ["Which rows survive the filter?", "Welche Zeilen bleiben nach dem Filter übrig?", "絞り込み後に残る行は？"],
            ["Where was the reviewed table exported?", "Wohin wurde die geprüfte Tabelle exportiert?", "確認済みの表の出力先は？"],
            ["Which exchange rate was applied?", "Welcher Wechselkurs wurde verwendet?", "適用した為替レートは？"],
        ],
        passages: [
            ["dataset.group_sum@1 groups by customer and sums amount.", "dataset.group_sum@1 gruppiert nach Kunde und addiert die Beträge.", "dataset.group_sum@1 は顧客別に金額を集計する。"],
            ["The CSV predicate keeps only paid rows.", "Der CSV-Filter behält nur bezahlte Zeilen.", "CSV の条件に一致する支払済みの行だけを残す。"],
            ["The approved export was saved to totals.csv.", "Der freigegebene Export liegt in totals.csv.", "承認済みの出力は totals.csv に保存された。"],
            ["The preview counts rows per customer.", "Die Vorschau zählt die Zeilen je Kunde.", "プレビューは顧客別の行数を表示する。"],
        ],
    },
    Scenario {
        questions: [
            ["Why did reconnect fail to resume the job?", "Warum lief der Job nach dem Wiederverbinden nicht weiter?", "再接続後にジョブが再開されなかった理由は？"],
            ["What happened to the receipt after return?", "Was geschah nach der Rückgabe mit dem Beleg?", "処理の終了後、受領証はどうなった？"],
            ["What triggered cancellation?", "Was löste den Abbruch aus?", "取り消しの原因は？"],
            ["How much GPU time was billed?", "Wie viel GPU-Zeit wurde berechnet?", "課金された GPU 時間は？"],
        ],
        passages: [
            ["reconnect denied: lease epoch mismatch, no redispatch", "Neuversand abgelehnt, Lease-Epoche veraltet", "リース世代が古いため再接続時の再送を拒否"],
            ["Settlement verified the returned receipt once.", "Die Abrechnung prüfte den Beleg genau einmal.", "精算時に返された受領証を一度だけ検証した。"],
            ["The owner canceled after the deadline.", "Der Eigentümer brach nach Fristablauf ab.", "期限切れ後に所有者が取り消した。"],
            ["A heartbeat renewed the lease before disconnect.", "Ein Heartbeat verlängerte die Lease vor der Trennung.", "切断前のハートビートでリースを更新した。"],
        ],
    },
    Scenario {
        questions: [
            ["Which translation of beacon was accepted?", "Welcher Zielbegriff wurde für beacon bestätigt?", "beacon の採用された訳語は？"],
            ["Who reviewed the glossary?", "Wer hat das Glossar geprüft?", "用語集を確認したのは誰？"],
            ["Which revision replaced the typo?", "Welche Revision behob den Tippfehler?", "誤字を修正した版は？"],
            ["When will this memory expire?", "Wann läuft dieser Eintrag ab?", "この記録の有効期限は？"],
        ],
        passages: [
            ["The approved term for beacon is Leuchtfeuer.", "Der bestätigte Eintrag für beacon lautet Leuchtfeuer.", "beacon の正式な訳語は Leuchtfeuer。"],
            ["Reviewer R9 signed the glossary.", "R9 zeichnete das Glossar ab.", "用語集に署名したのは R9。"],
            ["Revision 17 corrected a spelling error.", "Revision 17 korrigierte einen Schreibfehler.", "第17版で誤記を訂正した。"],
            ["The rejected alternative for beacon was Signal.", "Signal wurde als Übersetzung von beacon verworfen.", "beacon の別案 Signal は却下された。"],
        ],
    },
    Scenario {
        questions: [
            ["Which chapter is the reading position in?", "In welchem Kapitel liegt die Leseposition?", "読書位置は第何章？"],
            ["What did the traveler find on the bridge?", "Was fand die Reisende auf der Brücke?", "旅人が橋の上で拾った物は？"],
            ["Where did the ferry arrive?", "Wo legte die Fähre an?", "渡し船が着いた場所は？"],
            ["Who wrote the sequel?", "Wer schrieb die Fortsetzung?", "続編の作者は？"],
        ],
        passages: [
            ["Ready saved a bookmark in chapter four.", "Ready speicherte das Lesezeichen in Kapitel vier.", "Ready のしおりは第4章に保存された。"],
            ["On the bridge the traveler picked up a brass key.", "Auf der Brücke hob die Reisende einen Messingschlüssel auf.", "旅人は橋の上で真鍮の鍵を拾った。"],
            ["The ferry docked at the north pier.", "Die Fähre erreichte den Nordkai.", "渡し船は北桟橋に到着した。"],
            ["The chapter list begins with a prologue.", "Das Kapitelverzeichnis beginnt mit einem Prolog.", "目次は序章から始まる。"],
        ],
    },
    Scenario {
        questions: [
            ["When does the refund window close?", "Wie lange ist eine Erstattung möglich?", "返金の申請期限は？"],
            ["Which items are excluded from returns?", "Welche Artikel sind von der Rückgabe ausgeschlossen?", "返品できない商品は？"],
            ["What proof must accompany the request?", "Welchen Nachweis braucht der Antrag?", "申請に必要な証明書は？"],
            ["Which carrier handles pickup?", "Wer übernimmt die Abholung?", "集荷を担当する配送会社は？"],
        ],
        passages: [
            ["The reviewed refund paragraph allows 14 days.", "Der geprüfte Absatz nennt 14 Tage für Erstattungen.", "確認済みの段落では返金は14日以内。"],
            ["Personalized items cannot be returned.", "Personalisierte Artikel sind vom Umtausch und der Rückgabe ausgenommen.", "名入れ商品は返品対象外。"],
            ["A copy of the receipt must be attached.", "Eine Kopie des Kaufbelegs muss beiliegen.", "購入時のレシートの写しを添付する。"],
            ["The exchange window closes after 30 days.", "Die Umtauschfrist beträgt 30 Tage.", "交換の期限は30日。"],
        ],
    },
];

const DEV: [&str; 10] = ["Aster", "Birch", "Coral", "Dune", "Elm", "Frost", "Gale", "Hazel", "Iris", "Jade"];
const CHECK: [&str; 10] = ["Kite", "Larch", "Maple", "Nova", "Opal", "Pine", "Quartz", "Reed", "Sage", "Tide"];

pub(super) fn cases(split: Split) -> Vec<Case> {
    let labels = match split { Split::Development => DEV, Split::Check => CHECK };
    let mut cases = Vec::with_capacity(180);
    for (f, family) in Family::ALL.into_iter().enumerate() {
        let scenario = &SCENARIOS[f];
        for (d, document_language) in Language::ALL.into_iter().enumerate() {
            let mut docs = Vec::with_capacity(40);
            for (entity, label) in labels.iter().enumerate() {
                for (intent, passage) in scenario.passages.iter().enumerate() {
                    let ordinal = 120 * f + 40 * d + 4 * entity + intent;
                    // Invertible permutation modulo 601. No contiguous relevance blocks.
                    let id = ((ordinal * 197 + 113) % 601) as u16;
                    docs.push(Document { id, text: format!("[{label}] {}", passage[d]) });
                }
            }
            for (q, query_language) in Language::ALL.into_iter().enumerate() {
                for (intent, question) in scenario.questions.iter().enumerate() {
                    let entity = (f * 3 + intent * 7 + d * 2 + q) % labels.len();
                    let gold = if intent == 3 { vec![] } else { vec![(docs[4 * entity + intent].id, 3)] };
                    let mut documents = docs.clone();
                    documents.sort_by_key(|doc| doc.id);
                    cases.push(Case {
                        family, query_language, document_language, documents, gold,
                        question: format!("[{}] {}", labels[entity], question[q]),
                    });
                }
            }
        }
    }
    cases
}
