#![allow(clippy::expect_used)]
//! Bounded source exceptions and whole-word phone/ID labels.
mod corpus;

use corpus::{CLASSIFIERS, local, source_masks};

fn spellings(value: &str) -> [String; 4] {
    [
        value.to_owned(),
        value.bytes().map(|byte| format!("%{byte:02X}")).collect(),
        value
            .chars()
            .map(|ch| format!("\\u{:04x}", u32::from(ch)))
            .collect(),
        value
            .chars()
            .map(|ch| {
                if ('!'..='~').contains(&ch) {
                    char::from_u32(u32::from(ch) + 0xfee0).expect("fullwidth ASCII")
                } else {
                    ch
                }
            })
            .collect(),
    ]
}

#[test]
fn phone_word_family_preserves_number_lists() {
    for word in [
        "Microphone",
        "Headphone",
        "Gramophone",
        "Xylophone",
        "Saxophone",
        "Allophone",
        "Homophone",
        "Megaphone",
        "Hydrophone",
        "Idiophone",
        "Videophone",
        "Smartphone",
        "Earphone",
        "Radiotelephone",
        "MICROPHONE",
        "microphone",
        "MicroPhone",
        "HeadPhone",
        "GramoPhone",
        "XyloPhone",
        "SaxoPhone",
        "AlloPhone",
        "HomoPhone",
    ] {
        for plural in ["", "s"] {
            for suffix in [" number", " numbers", "Numbers", "_numbers", " values"] {
                for delimiter in [": ", " = "] {
                    for values in [
                        "128 16 1024",
                        "128 256 1024",
                        "1024 2048 4096 8192",
                        "200 201 429",
                    ] {
                        for input in spellings(&format!(
                            "{word}{plural}{suffix}{delimiter}{values}; retry."
                        )) {
                            for classify in CLASSIFIERS {
                                assert_eq!(local(classify, &input), input);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn phone_and_id_fields_keep_explicit_boundaries() {
    for label in [
        "Phone",
        "Phones",
        "Phone numbers",
        "Telephone numbers",
        "Mobile numbers",
        "Contact numbers",
        "User Phone",
        "user Phone",
        "user.ID",
        "Identifier",
        "Microphone IDs",
        "Headphone IDs",
    ] {
        for input in spellings(&format!("{label}: 128 256 1024; retry.")) {
            for classify in CLASSIFIERS {
                assert!(local(classify, &input).contains("[REDACTED"), "{input}");
            }
        }
    }
    for label in [
        "αphone",
        "Աphone",
        "Аphone",
        "phoneα",
        "phoneԱ",
        "phoneА",
        "grid",
        "solid",
        "idα",
        "αid",
        "userPhone",
        "customerPhone",
        "userId",
        "customerID",
        "ΑPhone",
        "АPhone",
        "ԱPhone",
        "用户ID",
    ] {
        for input in spellings(&format!("{label} numbers: 128 256 1024; retry.")) {
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input);
            }
        }
    }
}

#[test]
fn opaque_runs_remain_masked_inside_apparent_source_words() {
    for opaque in [
        "qzxvbnmlkjhg",
        "qzxvbnmlkjhgf",
        "qzxvbnmlkjhgfd",
        "qzxvbnmlkjhgfds",
        "qzxvbnmlkjhgfdsp",
        "qzxvbnmlkjhgfdspoiuy",
        "qzxvbnmlkjhgfdspoiuytrewazxcvbnm",
        "zyxwvutsrqponmlkjihgfedcbazyxwvu",
    ] {
        for symbol in [
            format!("{opaque}ResponseHandler"),
            format!("Provider{opaque}ResponseHandler"),
            format!("ProviderResponse+{opaque}ResponseHandler"),
            format!("ProviderResponse+{opaque}Ⅰhandler"),
            format!("ProviderResponse+{opaque}Αhandler"),
            format!("ProviderResponse+{opaque}Аhandler"),
            format!("ProviderResponse+{opaque}Աhandler"),
        ] {
            for (input, hidden) in spellings(&format!("Diagnostic {symbol}; retry."))
                .into_iter()
                .zip(spellings(opaque))
            {
                for classify in CLASSIFIERS {
                    assert!(!local(classify, &input).contains(&hidden), "{input}");
                }
            }
        }
    }
    for base in [
        "qzxvbnmlkjhgfdspoiuytrewazxcvbnm",
        "zyxwvutsrqponmlkjihgfedcbazyxwvu",
    ] {
        for position in [14, 15] {
            for ch in ['Α', 'А', 'Ա', 'Ⅰ', 'Ａ'] {
                let value = format!("{}{ch}{}", &base[..position], &base[position..]);
                for joiner in ["+", "."] {
                    for (input, hidden) in spellings(&format!(
                        "Diagnostic ProviderResponse{joiner}{value}; retry."
                    ))
                    .into_iter()
                    .zip(spellings(&value))
                    {
                        for classify in CLASSIFIERS {
                            assert!(!local(classify, &input).contains(&hidden), "{input}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn astra_round11_findings_and_number_controls() {
    let ids: Vec<String> =
        serde_json::from_str(include_str!("corpus/astra_round11/finding-ids.json")).expect("IDs");
    let mut counts = [0; 4];
    for line in include_str!("corpus/astra_round11/round4-corpus.jsonl").lines() {
        let row: serde_json::Value = serde_json::from_str(line).expect("fixture");
        let finding = ids.iter().any(|id| row["id"] == *id);
        let number = row["group"] == "number-label-control";
        if !finding && !number {
            continue;
        }
        let input = row["input"].as_str().expect("input");
        let explicit_id = number && row["note"].as_str().expect("note").contains(" IDs/");
        let index = if explicit_id {
            3
        } else if number && finding {
            0
        } else if number {
            1
        } else {
            2
        };
        counts[index] += 1;
        for classify in CLASSIFIERS {
            let actual = local(classify, input);
            if explicit_id {
                assert!(actual.contains("[REDACTED"), "{}", row["id"]);
            } else if number {
                assert_eq!(actual, input, "{}", row["id"]);
            } else {
                assert!(
                    !actual.contains(row["secret"].as_str().expect("value")),
                    "{}: {actual}",
                    row["id"]
                );
            }
        }
    }
    assert_eq!(counts, [432, 144, 27, 48]);
}

#[test]
fn compatibility_spelling_cannot_create_a_source_exception() {
    for value in [
        "convertProviderResponseToDictionaryⅠhandler",
        "convertProviderResponseToDictionaryKhandler",
        "convertProviderResponseToDictionaryＰhandler",
        "ｃｏｎｖｅｒｔＰｒｏｖｉｄｅｒＲｅｓｐｏｎｓｅＴｏＤｉｃｔｉｏｎａｒｙ",
    ] {
        for input in spellings(&format!("at {value} (provider.py:42)")) {
            for classify in CLASSIFIERS {
                assert!(local(classify, &input).contains("[REDACTED"), "{input}");
            }
        }
    }
}

#[test]
fn normalization_preserves_complete_address_and_scheme_context() {
    for text in [
        "request_id=req_ProviderResponseToDictionary",
        "at /workspace/convertProviderResponseToDictionary.rs:42",
    ] {
        for input in spellings(text) {
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input);
            }
        }
    }
    let address = "ConvertProviderResponseToDictionary@synthetic.example";
    for (input, encoded) in spellings(&format!("Account {address} rejected"))
        .into_iter()
        .zip(spellings(address))
    {
        let expected = input.replace(&encoded, "[email redacted]");
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, &input), expected, "{input}");
        }
    }
    let value = "MyAppConvertToDictionaryValue";
    for (input, encoded) in spellings(&format!("Bearer  {value}"))
        .into_iter()
        .zip(spellings(value))
    {
        for classify in CLASSIFIERS {
            assert!(!local(classify, &input).contains(&encoded), "{input}");
        }
    }
}

#[test]
fn ordinary_source_names_and_frames_stay_readable() {
    let mut masks = source_masks();
    // Exact text catches both new and wider masks. The original matrix groups
    // file names with other readable controls, so check that entire group.
    for (corpus, readable, masked) in [
        (include_str!("fixtures/astra_round8/corpus.jsonl"), 200, 0),
        (
            include_str!("corpus/astra_round9/fresh-corpus.jsonl"),
            325,
            0,
        ),
        (
            include_str!("corpus/astra_round9/source-siblings.jsonl"),
            195,
            36,
        ),
        (
            include_str!("corpus/astra_round10/round3-corpus.jsonl"),
            273,
            33,
        ),
        (
            include_str!("corpus/astra_round10/supplement-corpus.jsonl"),
            60,
            96,
        ),
        (
            include_str!("corpus/astra_round11/round4-corpus.jsonl"),
            158,
            67,
        ),
    ] {
        let mut counts = (0, 0);
        for line in corpus.lines() {
            let row: serde_json::Value = serde_json::from_str(line).expect("fixture");
            if !matches!(
                row["group"].as_str().expect("group"),
                "control"
                    | "source-expression"
                    | "language-frames"
                    | "frame-time-prose"
                    | "source-grammar"
                    | "python-frame"
                    | "source-keep"
                    | "source-r2-derived"
                    | "source-valid"
                    | "source-control"
            ) {
                continue;
            }
            let id = row["id"].as_str().expect("id");
            let input = row["input"].as_str().expect("input");
            assert_eq!(row["expected"], input.trim(), "{id}");
            let expected = if let Some(mask) = masks.remove(id) {
                counts.1 += 1;
                mask
            } else {
                counts.0 += 1;
                haider_protocol::error::neutralize_local_text(input.trim())
            };
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, input), expected, "{id}");
            }
        }
        assert_eq!(counts, (readable, masked));
    }
    assert!(masks.is_empty(), "unmatched source names: {masks:?}");
}
