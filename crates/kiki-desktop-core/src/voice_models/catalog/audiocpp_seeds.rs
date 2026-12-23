//! Generated from the audio.cpp v0.9.9 `model_specs` and the pinned HF snapshot.

use super::audiocpp::{AcSeedEntry, AcSeedFile, AcSeedPkg};

static SEED_AC_QWEN3_TTS_0_6B_BASE: AcSeedEntry = AcSeedEntry {
    id: "ac:qwen3_tts/0.6b-base",
    name: "Qwen3-TTS 0.6B Base",
    description: Some("Qwen3-TTS for controllable 10-language synthesis, 3-second voice cloning, CustomVoice, and VoiceDesign."),
    family: "qwen3_tts",
    variant: "0.6b-base",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "en", "ja", "ko", "de", "fr", "ru", "pt", "es", "it"],
    tasks: &["tts", "clone", "design"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference", "voice_design"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: Some(13),
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Qwen3-TTS-12Hz-0.6B-Base-GGUF/qwen3-tts-12hz-0.6b-base-q8_0.gguf", install_as: "qwen3-tts-12hz-0.6b-base-q8_0.gguf", bytes: 1991217728, sha256: Some("c7d0e6c9485a25ae1f6a4c0796f0023230a0051c44cbd2bd05d73770f2cce637") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Qwen3-TTS-12Hz-0.6B-Base-GGUF/qwen3-tts-12hz-0.6b-base-bf16.gguf", install_as: "qwen3-tts-12hz-0.6b-base-bf16.gguf", bytes: 2516161088, sha256: Some("b730cd6dfe549d7afd2b4735f57558744d5118db11ba0f7b8d2d42278cc431c7") },
        ] },
    ],
};

static SEED_AC_QWEN3_TTS_0_6B_CUSTOMVOICE: AcSeedEntry = AcSeedEntry {
    id: "ac:qwen3_tts/0.6b-customvoice",
    name: "Qwen3-TTS 0.6B CustomVoice",
    description: Some("Qwen3-TTS for controllable 10-language synthesis, 3-second voice cloning, CustomVoice, and VoiceDesign."),
    family: "qwen3_tts",
    variant: "0.6b-customvoice",
    revision: "ebba44113306dc996012876fda7ea0f0bd21b8f0",
    languages: &["zh", "en", "ja", "ko", "de", "fr", "ru", "pt", "es", "it"],
    tasks: &["tts", "clone", "design"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference", "voice_design"],
    voices: &["aiden", "dylan", "eric", "ono_anna", "ryan", "serena", "sohee", "uncle_fu", "vivian"],
    default_package: "Q8_0",
    recommended_rank: Some(11),
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "estebanstifli/audio.cpp-gguf", revision: "ebba44113306dc996012876fda7ea0f0bd21b8f0", path: "Qwen3-TTS-12Hz-0.6B-CustomVoice-GGUF/qwen3-tts-12hz-0.6b-customvoice-q8_0.gguf", install_as: "qwen3-tts-12hz-0.6b-customvoice-q8_0.gguf", bytes: 1710439392, sha256: Some("7ab6102b0192cc140473334ff69eaabb862b78e3472ee824419092f21859416d") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "estebanstifli/audio.cpp-gguf", revision: "ebba44113306dc996012876fda7ea0f0bd21b8f0", path: "Qwen3-TTS-12Hz-0.6B-CustomVoice-GGUF/qwen3-tts-12hz-0.6b-customvoice-bf16.gguf", install_as: "qwen3-tts-12hz-0.6b-customvoice-bf16.gguf", bytes: 2157329440, sha256: Some("c041b152d35ea5f6c107fae4319d04e04bada3b3d1b23ea8c3fc7cf90089196e") },
        ] },
    ],
};

static SEED_AC_QWEN3_TTS_1_7B_BASE: AcSeedEntry = AcSeedEntry {
    id: "ac:qwen3_tts/1.7b-base",
    name: "Qwen3-TTS 1.7B Base",
    description: Some("Qwen3-TTS for controllable 10-language synthesis, 3-second voice cloning, CustomVoice, and VoiceDesign."),
    family: "qwen3_tts",
    variant: "1.7b-base",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "en", "ja", "ko", "de", "fr", "ru", "pt", "es", "it"],
    tasks: &["tts", "clone", "design"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference", "voice_design"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: Some(12),
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Qwen3-TTS-12Hz-1.7B-Base-GGUF/qwen3-tts-12hz-1.7b-base-q8_0_v2.gguf", install_as: "qwen3-tts-12hz-1.7b-base-q8_0_v2.gguf", bytes: 2695186240, sha256: Some("92641a8022d521efd79a5db45e952589b3f2b781680f9abfcf26f075d37b86c6") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Qwen3-TTS-12Hz-1.7B-Base-GGUF/qwen3-tts-12hz-1.7b-base-bf16.gguf", install_as: "qwen3-tts-12hz-1.7b-base-bf16.gguf", bytes: 4203169600, sha256: Some("db237375e0f04d10fd0ac0afc2855e6844fdcb04a7d471e8a4b6c36bdb6030d7") },
        ] },
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Qwen3-TTS-12Hz-1.7B-Base-GGUF/qwen3-tts-12hz-1.7b-base-orig.gguf", install_as: "qwen3-tts-12hz-1.7b-base-orig.gguf", bytes: 4544284416, sha256: Some("8b7248c563cef53e269a4f168ce6e23a7d6117e77ae2aa1d51b1d64084a1550f") },
        ] },
    ],
};

static SEED_AC_QWEN3_TTS_1_7B_CUSTOMVOICE: AcSeedEntry = AcSeedEntry {
    id: "ac:qwen3_tts/1.7b-customvoice",
    name: "Qwen3-TTS 1.7B CustomVoice",
    description: Some("Qwen3-TTS for controllable 10-language synthesis, 3-second voice cloning, CustomVoice, and VoiceDesign."),
    family: "qwen3_tts",
    variant: "1.7b-customvoice",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "en", "ja", "ko", "de", "fr", "ru", "pt", "es", "it"],
    tasks: &["tts", "clone", "design"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference", "voice_design"],
    voices: &["aiden", "dylan", "eric", "ono_anna", "ryan", "serena", "sohee", "uncle_fu", "vivian"],
    default_package: "Q8_0",
    recommended_rank: Some(10),
    recommended: true,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Qwen3-TTS-12Hz-1.7B-CustomVoice-GGUF/qwen3-tts-12hz-1.7b-customvoice-q8_0.gguf", install_as: "qwen3-tts-12hz-1.7b-customvoice-q8_0.gguf", bytes: 2817055200, sha256: Some("c8ac3f94b6e73f137c0e7ecc9270bc8faec7a476ff799b87e48844d1d0987ac3") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Qwen3-TTS-12Hz-1.7B-CustomVoice-GGUF/qwen3-tts-12hz-1.7b-customvoice-bf16.gguf", install_as: "qwen3-tts-12hz-1.7b-customvoice-bf16.gguf", bytes: 4179155488, sha256: Some("5be0742e196ea9cd9ce0d7d8b69b0fc4fa8181b06cb0bd0591fb1dcdfce6c5a5") },
        ] },
    ],
};

static SEED_AC_QWEN3_TTS_1_7B_VOICEDESIGN: AcSeedEntry = AcSeedEntry {
    id: "ac:qwen3_tts/1.7b-voicedesign",
    name: "Qwen3-TTS 1.7B VoiceDesign",
    description: Some("Qwen3-TTS for controllable 10-language synthesis, 3-second voice cloning, CustomVoice, and VoiceDesign."),
    family: "qwen3_tts",
    variant: "1.7b-voicedesign",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "en", "ja", "ko", "de", "fr", "ru", "pt", "es", "it"],
    tasks: &["tts", "clone", "design"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference", "voice_design"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: Some(14),
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Qwen3-TTS-12Hz-1.7B-VoiceDesign-GGUF/qwen3-tts-12hz-1.7b-voicedesign-q8_0.gguf", install_as: "qwen3-tts-12hz-1.7b-voicedesign-q8_0.gguf", bytes: 2817000064, sha256: Some("b86e03d1d2077bbaed157ab7a7fc646c3e309e69afa52c5e1c86b622b4715057") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Qwen3-TTS-12Hz-1.7B-VoiceDesign-GGUF/qwen3-tts-12hz-1.7b-voicedesign-bf16.gguf", install_as: "qwen3-tts-12hz-1.7b-voicedesign-bf16.gguf", bytes: 4179100352, sha256: Some("f12c79e8c492f006b04f5ba823bebe512c9d46e13a7837081f1d34803b4bac0e") },
        ] },
    ],
};

static SEED_AC_BREEZE_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:breeze_tts",
    name: "BreezeTTS 2",
    description: Some("BreezeTTS 2 native GGUF package for instruction-conditioned text-to-speech and prompt-audio voice cloning with T5Gemma text conditioning, Qwen-style acoustic code generation, depth codebook decoding, and Mimi waveform decoding."),
    family: "breeze_tts",
    variant: "breeze_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "en"],
    tasks: &["tts", "clone", "design"],
    modes: &["offline", "streaming"],
    requires: &["voice_design", "style_control", "speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q4_0", quant: "Q4_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Breeze-TTS-2-GGUF/breeze-tts-2-q4_0.gguf", install_as: "breeze-tts-2-q4_0.gguf", bytes: 3794800192, sha256: Some("56b3cc598b1f9220b6fb23dc9eaa098a9a1d0cc6604298a76faac79eef4824b8") },
        ] },
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Breeze-TTS-2-GGUF/breeze-tts-2-q8_0.gguf", install_as: "breeze-tts-2-q8_0.gguf", bytes: 5079670336, sha256: Some("b17b89b1c21107c44e8d556ab0a856d7acd06bdd0c914e68e0e57f6e33f555a3") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Breeze-TTS-2-GGUF/breeze-tts-2-bf16.gguf", install_as: "breeze-tts-2-bf16.gguf", bytes: 7342918784, sha256: Some("5620623371e2011e9bb22389f12252d3969061adad139b3cdda6b1473a82a0d5") },
        ] },
    ],
};

static SEED_AC_CHATTERBOX: AcSeedEntry = AcSeedEntry {
    id: "ac:chatterbox",
    name: "Chatterbox",
    description: Some("Open-source Chatterbox family for expressive TTS and voice conversion, with emotion exaggeration control, fast generation, zero-shot voice cloning, and an integrated multilingual TTS path."),
    family: "chatterbox",
    variant: "standard",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["ar", "da", "de", "el", "en", "es", "fi", "fr", "hi", "it", "ja", "ko", "ms", "nl", "no", "pl", "pt", "sv", "sw", "tr", "zh"],
    tasks: &["tts", "clone", "vc"],
    modes: &["offline"],
    requires: &["speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Chatterbox-GGUF/chatterbox-q8_0.gguf", install_as: "chatterbox-q8_0.gguf", bytes: 2088399204, sha256: Some("45d71d8d248ba831014813bbbbba74c7d786dd9447c02090fe05c44344f69453") },
        ] },
        AcSeedPkg { key: "F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Chatterbox-GGUF/chatterbox-f16.gguf", install_as: "chatterbox-f16.gguf", bytes: 3744365922, sha256: Some("615371181a0bffe8239cf6f724d57f2b153618c52c31d526c8f20eacc763c6e1") },
        ] },
    ],
};

static SEED_AC_CHATTERBOX_TURBO: AcSeedEntry = AcSeedEntry {
    id: "ac:chatterbox_turbo",
    name: "Chatterbox Turbo",
    description: Some("Resemble AI's distilled 350M Chatterbox Turbo: GPT2 T3 backbone, GPT2 BPE tokenizer, and a 2-step meanflow S3Gen decoder for fast English TTS with a built-in voice."),
    family: "chatterbox_turbo",
    variant: "turbo",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en"],
    tasks: &["tts"],
    modes: &["offline"],
    requires: &[],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Chatterbox-Turbo-GGUF/chatterbox-turbo-q8_0.gguf", install_as: "chatterbox-turbo-q8_0.gguf", bytes: 699102368, sha256: Some("acf02bed2b9ac94e271a01f556526818161a28009120f2337b9e8e10035c42b6") },
        ] },
    ],
};

static SEED_AC_CONFUCIUS4_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:confucius4_tts",
    name: "Confucius4-TTS",
    description: Some("Confucius4-TTS is a multilingual voice-cloning TTS model packaged for audio.cpp with offline and streaming generation. It uses reference speech, language-aware text normalization, T2S semantic generation, S2A flow matching, style encoding, semantic audio features, and BigVGAN vocoding."),
    family: "confucius4_tts",
    variant: "confucius4_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "en", "ja", "ko", "de", "fr", "es", "id", "it", "th", "pt", "ru", "ms", "vi"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference", "long_form"],
    voices: &[],
    default_package: "ORIG",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Confucius4-TTS-GGUF/confucius4-tts-orig.gguf", install_as: "confucius4-tts-orig.gguf", bytes: 8192757760, sha256: Some("eec4ab3fae3cda1e8ec2b96599442def30dbc980ea817f42b94e073158536244") },
        ] },
    ],
};

static SEED_AC_COSYVOICE3: AcSeedEntry = AcSeedEntry {
    id: "ac:cosyvoice3",
    name: "CosyVoice3",
    description: Some("Fun-CosyVoice3 native GGUF package for text-to-speech, voice cloning and speech-to-speech voice conversion using S3 speech tokens, causal masked flow mel decoding, CAM++ speaker conditioning, and causal HiFT waveform decoding."),
    family: "cosyvoice3",
    variant: "cosyvoice3",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "en", "ja", "ko", "de", "es", "fr", "it", "ru", "yue"],
    tasks: &["tts", "clone", "vc"],
    modes: &["offline"],
    requires: &["speaker_reference", "style_control"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "CosyVoice3-GGUF/cosyvoice3-q8_0.gguf", install_as: "cosyvoice3-q8_0.gguf", bytes: 2257658336, sha256: Some("d13bd731ead92d6d514d5749d9b59ea1b3ae735569fa46978250caaf5c983133") },
        ] },
        AcSeedPkg { key: "F32", quant: "F32", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "CosyVoice3-GGUF/cosyvoice3-f32.gguf", install_as: "cosyvoice3-f32.gguf", bytes: 6995036864, sha256: Some("68f8242bab325e8de1c80e179444b1f758248951d4283d8124e03fe182e74f34") },
        ] },
    ],
};

static SEED_AC_DOTS_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:dots_tts",
    name: "DotTTS",
    description: Some("DotTTS is a multilingual zero-shot TTS, voice-cloning, and speech-editing model family packaged for audio.cpp with SOAR and MeanFlow generation, prompt-audio plus prompt-text prefill, speaker-reference conditioning, language tags, multiple synthesis templates, long-form text chunking, and true streaming audio output."),
    family: "dots_tts",
    variant: "dots_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["multilingual"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference", "style_control", "long_form"],
    voices: &[],
    default_package: "SOAR_Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "SOAR_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "DotTTS-SOAR-GGUF/dots-tts-soar-q8_0.gguf", install_as: "dots-tts-soar-q8_0.gguf", bytes: 2962751232, sha256: Some("2ac144eacc02ff47b37988a924a0480ed2fe3756790c51c1943348eba34dae27") },
        ] },
        AcSeedPkg { key: "SOAR_BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "DotTTS-SOAR-GGUF/dots-tts-soar-bf16.gguf", install_as: "dots-tts-soar-bf16.gguf", bytes: 4788732064, sha256: Some("b4e028cf4b536b6a249799421738ed3b4c78794a9e9293c2f9da0448076bc0a1") },
        ] },
        AcSeedPkg { key: "MF_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "DotTTS-MF-GGUF/dots-tts-mf-q8_0.gguf", install_as: "dots-tts-mf-q8_0.gguf", bytes: 2965377472, sha256: Some("abc4c27db2a6750119d70f5e66e9c268c80c47ff4659867bbba124717f05ae7a") },
        ] },
        AcSeedPkg { key: "MF_BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "DotTTS-MF-GGUF/dots-tts-mf-bf16.gguf", install_as: "dots-tts-mf-bf16.gguf", bytes: 4791358304, sha256: Some("4738dd818d4a5be1ad0162c2828711da99182ab044b7d72a7833facd6cc0b7f8") },
        ] },
        AcSeedPkg { key: "EDIT_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "DotTTS-Edit-GGUF/dots-tts-edit-q8_0.gguf", install_as: "dots-tts-edit-q8_0.gguf", bytes: 2962805408, sha256: Some("5f2df7c42849feaaa4b3f0808b72804132bee6e6314563125973b15fc1e3a122") },
        ] },
        AcSeedPkg { key: "EDIT_BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "DotTTS-Edit-GGUF/dots-tts-edit-bf16.gguf", install_as: "dots-tts-edit-bf16.gguf", bytes: 4788786240, sha256: Some("3f4711edcb28a1688462eaba75711bf073514fbd5336a1141b88430d4c6a884f") },
        ] },
    ],
};

static SEED_AC_DRAMABOX: AcSeedEntry = AcSeedEntry {
    id: "ac:dramabox",
    name: "DramaBox",
    description: Some("DramaBox is an English expressive TTS and voice-cloning model packaged for audio.cpp as a standalone GGUF bundle. It combines Gemma text conditioning, diffusion sampling, reference-audio conditioning, long-form chunking, and 48 kHz stereo output."),
    family: "dramabox",
    variant: "dramabox",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en"],
    tasks: &["tts", "clone"],
    modes: &["offline"],
    requires: &["speaker_reference", "style_control", "long_form"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "DramaBox-GGUF/dramabox-q8_0.gguf", install_as: "dramabox-q8_0.gguf", bytes: 18942803808, sha256: Some("75e7e80fc748defb188cb902c34c62bc12539a7bba477215dccf59a7218a451e") },
        ] },
    ],
};

static SEED_AC_FIRERED_AUDIO: AcSeedEntry = AcSeedEntry {
    id: "ac:firered_audio",
    name: "FireRedAudio",
    description: Some("FireRedAudio native GGUF package for generation paths backed by a Qwen3.5 hybrid backbone, FireRed RedAE conditioning, RedPatchEncoder, RedDiT latent flow, and RedAE waveform decoding."),
    family: "firered_audio",
    variant: "firered_audio",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "en"],
    tasks: &["asr", "tts", "clone", "design", "edit"],
    modes: &["offline"],
    requires: &["speaker_reference", "style_control", "voice_design", "prompt_editing"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "FireRedAudio-GGUF/firered-audio-orig.gguf", install_as: "firered-audio-orig.gguf", bytes: 25023730464, sha256: Some("65e06f42df890d2b4ac6a97c21eea33cfd570a4bca4a6e32912e6e55f94d89c6") },
        ] },
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "FireRedAudio-GGUF/firered-audio-q8_0.gguf", install_as: "firered-audio-q8_0.gguf", bytes: 13974619296, sha256: Some("739171502a52fd1f1eb1ada1c0736ce453d82767190f9ebfe90cb8ecab2e028e") },
        ] },
    ],
};

static SEED_AC_FIREREDTTS3: AcSeedEntry = AcSeedEntry {
    id: "ac:fireredtts3",
    name: "FireRedTTS3",
    description: Some("FireRedTTS3 family for Base zero-shot voice cloning and Instruct instruction-conditioned TTS, voice design, semantic edit, and acoustic edit with Qwen3 autoregressive hidden-state generation, FireRed DiT latent patch flow, and RedAE waveform decoding."),
    family: "fireredtts3",
    variant: "fireredtts3",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["Chinese", "English", "Cantonese", "Japanese", "Korean", "Spanish", "French", "Russian", "Arabic", "Turkish", "Indonesian", "Portuguese", "Italian", "Dutch", "Vietnamese", "German", "Ukrainian", "Thai", "Polish", "Romanian", "Greek", "Czech", "Finnish", "Hindi", "ZH_Anhui", "ZH_Fujian", "ZH_Gansu", "ZH_Guizhou", "ZH_Hebei", "ZH_Henan", "ZH_Hubei", "ZH_Hunan", "ZH_Jiangxi", "ZH_Liaoning", "ZH_Minnan", "ZH_Ningxia", "ZH_Shaanxi", "ZH_Shandong", "ZH_Shanghai", "ZH_Shanxi", "ZH_Sichuan", "ZH_Tianjin", "ZH_Wenzhou", "ZH_Wu", "ZH_Yunnan"],
    tasks: &["tts", "clone", "design"],
    modes: &["offline"],
    requires: &["speaker_reference", "style_control", "voice_design"],
    voices: &[],
    default_package: "INSTRUCT_Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "INSTRUCT_ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "FireRedTTS3-Instruct-GGUF/fireredtts3-instruct-orig.gguf", install_as: "fireredtts3-instruct-orig.gguf", bytes: 12264722272, sha256: Some("29b1100f818f7aed695842285ad67aa018fa0197d738a3ced0dba285c93820c0") },
        ] },
        AcSeedPkg { key: "INSTRUCT_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "FireRedTTS3-Instruct-GGUF/fireredtts3-instruct-q8_0.gguf", install_as: "fireredtts3-instruct-q8_0.gguf", bytes: 4149194336, sha256: Some("07874b41bd590772655733f90fad18f800f7dbe7a8aa6089b8a29d1dd0ab3d69") },
        ] },
        AcSeedPkg { key: "BASE_ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "FireRedTTS3-Base-GGUF/fireredtts3-base-orig.gguf", install_as: "fireredtts3-base-orig.gguf", bytes: 12301254464, sha256: Some("6702457ded13b49ae7c5bfe1e783bb2f88cc06872d4bb11dd4860cc25d04167b") },
        ] },
        AcSeedPkg { key: "BASE_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "FireRedTTS3-Base-GGUF/fireredtts3-base-q8_0.gguf", install_as: "fireredtts3-base-q8_0.gguf", bytes: 4180336192, sha256: Some("936b7c8f717e734d2f4333060c3ff905c0eee03d83d80b0038548a461251aafa") },
        ] },
    ],
};

static SEED_AC_FISH_AUDIO: AcSeedEntry = AcSeedEntry {
    id: "ac:fish_audio",
    name: "Fish Audio S2 Pro",
    description: Some("Fish Audio S2 Pro text-to-speech model for expressive speech across 80+ languages, with automatic language handling, inline prosody/emotion controls, and rapid voice cloning from short reference samples."),
    family: "fish_audio",
    variant: "fish_audio",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["80+ languages"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Fish-Audio-S2-Pro-GGUF/fish-audio-s2-pro-q8_0.gguf", install_as: "fish-audio-s2-pro-q8_0.gguf", bytes: 6317915552, sha256: Some("4f051347079cfb61f9ef2996f67057229e486fefce31374721b5690940dfc34a") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Fish-Audio-S2-Pro-GGUF/fish-audio-s2-pro-bf16.gguf", install_as: "fish-audio-s2-pro-bf16.gguf", bytes: 10229282400, sha256: Some("b938ecf9968fc0a432c04d2b05cc6f729663017d1b1c0a079c90e3c504750447") },
        ] },
    ],
};

static SEED_AC_GRADIUM_PHONON: AcSeedEntry = AcSeedEntry {
    id: "ac:gradium_phonon",
    name: "Gradium Phonon",
    description: Some("Gradium's Phonon text-to-speech: a small flow-matching language model with a Mimi decoder, a descendant of Kyutai's pocket-tts, for real-time local synthesis on CPU and GPU with prepared voices."),
    family: "gradium_phonon",
    variant: "gradium_phonon",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "fr", "de", "es", "pt", "ar", "nl", "fi", "hi", "it", "ja", "ko", "no", "pl", "sv"],
    tasks: &["tts"],
    modes: &["offline", "streaming"],
    requires: &["built_in_voices", "long_form"],
    voices: &[],
    default_package: "40M_FR_Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "40M_FR_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-fr/phonon-40m-fr-q8_0.gguf", install_as: "phonon-40m-fr-q8_0.gguf", bytes: 95278976, sha256: Some("659b36edb82884879cd2dea1386692158b76ff38045eb2064188512a2224aae8") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-fr/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("a8c97074fdb4044fc8da2873bdccd8b2a64beeedab859d241d5fc11c0c400aad") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-fr/README.md", install_as: "README.md", bytes: 2153, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-fr/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-fr/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 12124, sha256: None },
        ] },
        AcSeedPkg { key: "40M_MULTILINGUAL_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-multilingual/phonon-40m-multilingual-q8_0.gguf", install_as: "phonon-40m-multilingual-q8_0.gguf", bytes: 95272800, sha256: Some("7b45487841095aade29d48b520d9564b651f08538fc7b32e6afa92bfb43ac26b") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-multilingual/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("dc537478eaadc1a5257fcda2e3501ab81e14c111a5d95a5838f350db2afd0f1a") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-multilingual/README.md", install_as: "README.md", bytes: 2256, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-multilingual/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-multilingual/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 10785, sha256: None },
        ] },
        AcSeedPkg { key: "40M_AR_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ar/phonon-40m-ar-q8_0.gguf", install_as: "phonon-40m-ar-q8_0.gguf", bytes: 95286848, sha256: Some("54e0524bb5ec1c4b5fae4fa7be53c2630e5fc3980d29abed2feead9a37ee74d6") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ar/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("5e7ab363c3cc115106192eaa89e54e4f4be3a9d2e3f74036d8e7edf8cf50e452") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ar/README.md", install_as: "README.md", bytes: 2178, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ar/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ar/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 9895, sha256: None },
        ] },
        AcSeedPkg { key: "40M_NL_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-nl/phonon-40m-nl-q8_0.gguf", install_as: "phonon-40m-nl-q8_0.gguf", bytes: 95278688, sha256: Some("72889fe9ec3fdf08627a3b3fb141125026bcb8bb3ff9c71041e23fd301184f93") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-nl/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("5ee0a158f794a2046a64d40e32ba8cbc43f28f18a8407583f4905d2564599c30") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-nl/README.md", install_as: "README.md", bytes: 2147, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-nl/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-nl/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 9830, sha256: None },
        ] },
        AcSeedPkg { key: "40M_FI_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-fi/phonon-40m-fi-q8_0.gguf", install_as: "phonon-40m-fi-q8_0.gguf", bytes: 95280224, sha256: Some("0bcbdde6cf32294e35e39ebe39f4bcd971288f10b81a2739469c76a42705d2f6") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-fi/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("614ce7d89f700ac80e0f218f99d02ddaf4adc88781e5783f5ee038b61d169e6c") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-fi/README.md", install_as: "README.md", bytes: 2144, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-fi/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-fi/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 9845, sha256: None },
        ] },
        AcSeedPkg { key: "40M_HI_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-hi/phonon-40m-hi-q8_0.gguf", install_as: "phonon-40m-hi-q8_0.gguf", bytes: 95296640, sha256: Some("c9bbd5b2380d75c5521ed90139654feb347bcf8647b29d8665749c77ec5b1df2") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-hi/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("af8452079ab3e69f60509e8d7467129c7a883abff54fdea822f1811880e07b80") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-hi/README.md", install_as: "README.md", bytes: 2215, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-hi/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-hi/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 9988, sha256: None },
        ] },
        AcSeedPkg { key: "40M_IT_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-it/phonon-40m-it-q8_0.gguf", install_as: "phonon-40m-it-q8_0.gguf", bytes: 95279456, sha256: Some("ca333a9408e26fa6a4a6b092184e17ccd573ea152c25297db5120fab34a62ebf") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-it/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("008eb371f8ffba5d539f86bc8d802f0edc285f8b61be6d8d7cb0a585346bb107") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-it/README.md", install_as: "README.md", bytes: 2151, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-it/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-it/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 9832, sha256: None },
        ] },
        AcSeedPkg { key: "40M_JA_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ja/phonon-40m-ja-q8_0.gguf", install_as: "phonon-40m-ja-q8_0.gguf", bytes: 95274656, sha256: Some("6530ddc0a84d4c5268b0426b9fc13019c823b2e383597e998898b4f1c1527a36") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ja/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("d78325a8091467452e3fa10c0e645e4aa555ebbb524c5a0932fb466a9358e977") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ja/README.md", install_as: "README.md", bytes: 2171, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ja/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ja/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 10068, sha256: None },
        ] },
        AcSeedPkg { key: "40M_KO_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ko/phonon-40m-ko-q8_0.gguf", install_as: "phonon-40m-ko-q8_0.gguf", bytes: 95277472, sha256: Some("05e491dec25143f872d98be8b8e719461afb961c4cbd2e3cd7e5f10f4c8c5c2a") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ko/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("4a76e3455ff366269fa6f9ea7ba0863f1da29bee12cfc2db7b639d3ebeef6736") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ko/README.md", install_as: "README.md", bytes: 2167, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ko/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-ko/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 9894, sha256: None },
        ] },
        AcSeedPkg { key: "40M_NO_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-no/phonon-40m-no-q8_0.gguf", install_as: "phonon-40m-no-q8_0.gguf", bytes: 95279072, sha256: Some("d08cc6b678b8dafeec5a3ebb78c735f83d9abf7d1a52ddd17a27ee2872df7cb7") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-no/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("6251b70a74add25e6259b39d6976696df5665f29428f01c2363f120e01be6fcd") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-no/README.md", install_as: "README.md", bytes: 2150, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-no/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-no/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 9843, sha256: None },
        ] },
        AcSeedPkg { key: "40M_PL_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-pl/phonon-40m-pl-q8_0.gguf", install_as: "phonon-40m-pl-q8_0.gguf", bytes: 95280064, sha256: Some("68542cdeae8115d83b43e69afa85cf48bb3ff5df391a37e5d6a234f2de749700") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-pl/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("a9e4d879b4b0c603526e1ab1cf7505203bf686622e63f84db2584c8ad5bab1d2") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-pl/README.md", install_as: "README.md", bytes: 2147, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-pl/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-pl/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 9859, sha256: None },
        ] },
        AcSeedPkg { key: "40M_SV_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-sv/phonon-40m-sv-q8_0.gguf", install_as: "phonon-40m-sv-q8_0.gguf", bytes: 95279232, sha256: Some("2504e8dc3cefc28a0663603411c6103c1f3e5823b9f37b0318e6fd3412e57f0c") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-sv/default-voice.safetensors", install_as: "default-voice.safetensors", bytes: 256136, sha256: Some("6953a55b8c8572aa157cd15e53b08c0617c2ba41e1c07001f271f7f13e42e846") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-sv/README.md", install_as: "README.md", bytes: 2149, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-sv/LICENSE", install_as: "LICENSE", bytes: 19347, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Gradium-Phonon-GGUF/40m-sv/UPSTREAM.md", install_as: "UPSTREAM.md", bytes: 9834, sha256: None },
        ] },
    ],
};

static SEED_AC_HIGGS_AUDIO_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:higgs_audio_tts",
    name: "Higgs Audio v3 TTS",
    description: Some("Boson AI conversational TTS model for expressive speech across 100+ languages, zero-shot voice cloning, and inline control over emotion, style, prosody, pauses, and sound effects."),
    family: "higgs_audio_tts",
    variant: "higgs_audio_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["100+ languages"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Higgs-Audio-v3-TTS-4B-GGUF/higgs-audio-v3-tts-4b-q8_0.gguf", install_as: "higgs-audio-v3-tts-4b-q8_0.gguf", bytes: 5095359136, sha256: Some("cfa5cc01adcd199dfcf1baf0f610aa474cda83418fd1802aa6defa82d956a0e4") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Higgs-Audio-v3-TTS-4B-GGUF/higgs-audio-v3-tts-4b-bf16.gguf", install_as: "higgs-audio-v3-tts-4b-bf16.gguf", bytes: 8501592736, sha256: Some("d9fc55bee3e0d1e84eb9ffec779355c870190487bdaa4a2d26b99c1b1f40c12b") },
        ] },
    ],
};

static SEED_AC_INDEX_TTS2_2: AcSeedEntry = AcSeedEntry {
    id: "ac:index_tts2/2",
    name: "IndexTTS2",
    description: Some("Zero-shot TTS system with voice cloning, emotion-speaker decoupling, text or audio emotion control, and explicit duration control. Variant v2 covers Chinese and English; variant v2.5 (config version 2.5) adds multilingual tiktoken tokenization with Japanese, Spanish and Arabic support."),
    family: "index_tts2",
    variant: "2",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "en", "ja", "es", "ar"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["emotion_control", "speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "IndexTTS2-GGUF/index-tts2-q8_0.gguf", install_as: "index-tts2-q8_0.gguf", bytes: 3633895968, sha256: Some("a56e09f49fd39a894dfe1b065ab94884e9ed3515a92f75aff06fb6e6714b6b2c") },
        ] },
        AcSeedPkg { key: "F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "IndexTTS2-GGUF/index-tts2-f16.gguf", install_as: "index-tts2-f16.gguf", bytes: 4646905664, sha256: Some("4bed1d526a81a7a7bfd5ebd72006bf7168ef061261b9d85b6dce30cfc882fda8") },
        ] },
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "IndexTTS2-GGUF/index-tts2-orig.gguf", install_as: "index-tts2-orig.gguf", bytes: 8084559360, sha256: Some("3affa94a9b02040fa06774c6047806bbc0f0a90d57ab4de7e50d31d1b19f0350") },
        ] },
    ],
};

static SEED_AC_INDEX_TTS2_2_5: AcSeedEntry = AcSeedEntry {
    id: "ac:index_tts2/2.5",
    name: "IndexTTS2.5",
    description: Some("Zero-shot TTS system with voice cloning, emotion-speaker decoupling, text or audio emotion control, and explicit duration control. Variant v2 covers Chinese and English; variant v2.5 (config version 2.5) adds multilingual tiktoken tokenization with Japanese, Spanish and Arabic support."),
    family: "index_tts2",
    variant: "2.5",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "en", "ja", "es", "ar"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["emotion_control", "speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "IndexTTS2.5-GGUF/index-tts2_5-q8_0.gguf", install_as: "index-tts2_5-q8_0.gguf", bytes: 3502960096, sha256: Some("d1ab7b5c3f5ecf2bcd285753be76c7290b0a54939a76b7c39e8f886f80cf6b5c") },
        ] },
        AcSeedPkg { key: "F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "IndexTTS2.5-GGUF/index-tts2_5-f16.gguf", install_as: "index-tts2_5-f16.gguf", bytes: 4547359840, sha256: Some("505f896d83aa5d309a3180e5e72f95a9b192c95930d6d9d534b93c0ca8b42e73") },
        ] },
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "IndexTTS2.5-GGUF/index-tts2_5-orig.gguf", install_as: "index-tts2_5-orig.gguf", bytes: 7885098208, sha256: Some("cfbf964b7692395a9cc93f57ba62ed4b069e367478254fec8180282f205c5d75") },
        ] },
    ],
};

static SEED_AC_INFLECT_V2: AcSeedEntry = AcSeedEntry {
    id: "ac:inflect_v2",
    name: "Inflect Micro v2",
    description: Some("Compact English VITS text-to-speech models with a native GGML inference path and an external eSpeak-ng phonemizer."),
    family: "inflect_v2",
    variant: "inflect_v2",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en"],
    tasks: &["tts"],
    modes: &["offline"],
    requires: &["long_form"],
    voices: &[],
    default_package: "ORIG",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Inflect-Micro-v2-GGUF/inflect-micro-v2-orig.gguf", install_as: "inflect-micro-v2-orig.gguf", bytes: 72082592, sha256: Some("9d01cfe6a94592f544f8dde273d89c9ec5cd0fd4720c2a46becbf517bba06b1c") },
        ] },
    ],
};

static SEED_AC_IRODORI_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:irodori_tts",
    name: "Irodori-TTS",
    description: Some("Japanese TTS with RF and MeanFlow checkpoints, supporting zero-shot voice cloning, automatic duration prediction, multimodal voice design, and emoji-style control."),
    family: "irodori_tts",
    variant: "irodori_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["ja"],
    tasks: &["tts", "clone", "design"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference", "voice_design"],
    voices: &[],
    default_package: "V4_SMALL_Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "V4_SMALL_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-v4-Small-GGUF/irodori-tts-v4-small-q8_0.gguf", install_as: "irodori-tts-v4-small-q8_0.gguf", bytes: 1368994144, sha256: Some("9be716e8ab66c887417acf446d198e5dc53f1669bb90136a410706232f1a0d38") },
        ] },
        AcSeedPkg { key: "V4_1_ANIME_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-v4-Small-GGUF/irodori-tts-v4.1-anime-q8_0.gguf", install_as: "irodori-tts-v4.1-anime-q8_0.gguf", bytes: 1112550112, sha256: Some("858daf47b0439f3750c88e70658b3bbba5457ca38f1bd79b67be950be7a33d00") },
        ] },
        AcSeedPkg { key: "V4_SMALL_F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-v4-Small-GGUF/irodori-tts-v4-small-f16.gguf", install_as: "irodori-tts-v4-small-f16.gguf", bytes: 1762151136, sha256: Some("9bf7e431597f21d1ee4fd48fd4f0bbdc83c83ba6f47c6e4ea0557cbf69aaeda5") },
        ] },
        AcSeedPkg { key: "600M_V3_VOICEDESIGN_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-600M-v3-VoiceDesign-GGUF/irodori-tts-600m-v3-voicedesign-q8_0.gguf", install_as: "irodori-tts-600m-v3-voicedesign-q8_0.gguf", bytes: 1272143168, sha256: Some("e7bb696b9fa59b59fb51935a3db08c0552c383cc1f2ad8927544864f672e4527") },
        ] },
        AcSeedPkg { key: "600M_V3_VOICEDESIGN_F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-600M-v3-VoiceDesign-GGUF/irodori-tts-600m-v3-voicedesign-f16.gguf", install_as: "irodori-tts-600m-v3-voicedesign-f16.gguf", bytes: 1463790784, sha256: Some("006ec83aff079162a7a3aa038de9a57fa3d81ad47ed845c4a435e39ad206e6f1") },
        ] },
        AcSeedPkg { key: "500M_V3_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-500M-v3-GGUF/irodori-tts-500m-v3-q8_0.gguf", install_as: "irodori-tts-500m-v3-q8_0.gguf", bytes: 1093742688, sha256: Some("2442786d5e4c102759bac44b87b8ed987ba66fd6af640f6dc1b98598af1485a3") },
        ] },
        AcSeedPkg { key: "V4_1_SMALL_MF_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-v4-Small-GGUF/irodori-tts-v4.1-small-mf-q8_0.gguf", install_as: "irodori-tts-v4.1-small-mf-q8_0.gguf", bytes: 1368276320, sha256: Some("a450c277a29b771bde3ceb21fd753bfb9a61c93aef952e0a3b20ad8d3facbbcd") },
        ] },
        AcSeedPkg { key: "V4_1_SMALL_MF_F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-v4-Small-GGUF/irodori-tts-v4.1-small-mf-f16.gguf", install_as: "irodori-tts-v4.1-small-mf-f16.gguf", bytes: 1768191712, sha256: Some("fd3391b40eea2e8061ac507dfa2402980a382f245713218d553fd7904fe223d1") },
        ] },
        AcSeedPkg { key: "500M_V3_F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-500M-v3-GGUF/irodori-tts-500m-v3-f16.gguf", install_as: "irodori-tts-500m-v3-f16.gguf", bytes: 1254816224, sha256: Some("d8cb39d6dd6929eb4de1c3e8f508d4322402d3424b553cf52006d5ef2d37546b") },
        ] },
    ],
};

static SEED_AC_IRODORI_TTS_V5: AcSeedEntry = AcSeedEntry {
    id: "ac:irodori_tts_v5",
    name: "Irodori-TTS v5",
    description: Some("Japanese TTS with RF and MeanFlow v5 checkpoints: voice and style captions, annotation tags, zero-shot voice cloning, automatic duration prediction and continuation of preceding speech."),
    family: "irodori_tts_v5",
    variant: "irodori_tts_v5",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["ja"],
    tasks: &["tts", "clone", "design"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference", "voice_design"],
    voices: &[],
    default_package: "SMALL_Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "SMALL_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-v5-Small-GGUF/irodori-tts-v5-small-q8_0.gguf", install_as: "irodori-tts-v5-small-q8_0.gguf", bytes: 1917885920, sha256: Some("d655bebd0e623cd2d9e56778ac31168112d4e901a8af7bc7ae6de58419c4a10b") },
        ] },
        AcSeedPkg { key: "SMALL_F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-v5-Small-GGUF/irodori-tts-v5-small-f16.gguf", install_as: "irodori-tts-v5-small-f16.gguf", bytes: 2595707104, sha256: Some("938928392cd41f1090f64396f4da45442e4ed31ee9527f6b9f2dcb4c4e523d05") },
        ] },
        AcSeedPkg { key: "SMALL_MF_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-v5-Small-GGUF/irodori-tts-v5-small-mf-q8_0.gguf", install_as: "irodori-tts-v5-small-mf-q8_0.gguf", bytes: 1925535552, sha256: Some("cd071c3effd11d65e2742a1de7843d78813ee62701d7e359b7924d6ed0022764") },
        ] },
        AcSeedPkg { key: "SMALL_MF_F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Irodori-TTS-v5-Small-GGUF/irodori-tts-v5-small-mf-f16.gguf", install_as: "irodori-tts-v5-small-mf-f16.gguf", bytes: 2610115136, sha256: Some("893e6684460acda7ad75d81dcc8bf8fe416cc9faf16f908dc9aa27213d99ea74") },
        ] },
    ],
};

static SEED_AC_KALE_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:kale_tts",
    name: "kale-tts-1",
    description: Some("Small English text-to-speech with 10 designed voices (8 US, 2 British): kale-tts-1-tiny (45.7M, Ettin word reader) and kale-tts-1-nano (7.5M). Distilled from kale-tts-1-base (Kokoro-82M fine-tuned), with a frame-rate source-filter decoder. Text goes through the model's own word list; eSpeak-ng reads only numbers and words not in it."),
    family: "kale_tts",
    variant: "kale_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en-us", "en-gb"],
    tasks: &["tts"],
    modes: &["offline"],
    requires: &["built_in_voices", "long_form"],
    voices: &[],
    default_package: "1_NANO_F32",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "1_NANO_F32", quant: "F32", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "kale-tts-1-GGUF/kale-tts-1-nano-f32.gguf", install_as: "kale-tts-1-nano-f32.gguf", bytes: 39357540, sha256: Some("55e1eb425bf378fc5d028dd4cdff71dd3f30e2e72163b0a6d52f2e5afa51c29a") },
        ] },
        AcSeedPkg { key: "1_TINY_F32", quant: "F32", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "kale-tts-1-GGUF/kale-tts-1-tiny-f32.gguf", install_as: "kale-tts-1-tiny-f32.gguf", bytes: 194146596, sha256: Some("507337d5c9b215d8e605245bb6bb3b15ec85f6dbd28f0b27e6fca7b915d827c3") },
        ] },
    ],
};

static SEED_AC_KITTEN_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:kitten_tts",
    name: "KittenTTS",
    description: Some("Native KittenTTS Mini 0.8 and multilingual KittenTTS 2 Mini with shared ALBERT, prosody predictor and iSTFTNet inference."),
    family: "kitten_tts",
    variant: "kitten_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "de", "es", "it", "pt", "ru", "hi", "fr", "da", "fi", "ja", "ko", "nl", "sv", "sw", "tr"],
    tasks: &["tts"],
    modes: &["offline"],
    requires: &["built_in_voices", "long_form"],
    voices: &[],
    default_package: "ORIG",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "KittenTTS-GGUF/kitten-tts-mini-0.8-orig.gguf", install_as: "kitten-tts-mini-0.8-orig.gguf", bytes: 302167648, sha256: Some("485a50101b6c16e98c842f231780789d54136ffb07a6cacb33dc0735103274d7") },
        ] },
        AcSeedPkg { key: "F32", quant: "F32", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "KittenTTS-GGUF/kitten-tts-2-mini-f32.gguf", install_as: "kitten-tts-2-mini-f32.gguf", bytes: 388796544, sha256: Some("25d3209988f19f74a9236902270ff9bc06720eb4f484f994974a712cfcf2cb54") },
        ] },
    ],
};

static SEED_AC_KITTEN_TTS2: AcSeedEntry = AcSeedEntry {
    id: "ac:kitten_tts2",
    name: "Kitten TTS 2",
    description: Some("Native multilingual Kitten TTS 2 Qwen3 speech generation, S3 meanflow decoder, and reference-audio voice cloning."),
    family: "kitten_tts2",
    variant: "kitten_tts2",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "ar", "zh", "fr", "de", "hi", "it", "pt", "ru", "es", "nl", "id", "ja", "ko", "pl", "tr"],
    tasks: &["tts", "clone"],
    modes: &["offline"],
    requires: &["built_in_voices", "long_form", "speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "KittenTTS2-GGUF/kitten-tts2-20261021-q8_0.gguf", install_as: "kitten-tts2-20261021-q8_0.gguf", bytes: 3343404128, sha256: Some("cd67d70466344b41e5e6c7fa317d09e88f499d2973e030d35c969dc8c7c84ff5") },
        ] },
        AcSeedPkg { key: "Q4_0", quant: "Q4_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "KittenTTS2-GGUF/kitten-tts2-20261021-q4_0.gguf", install_as: "kitten-tts2-20261021-q4_0.gguf", bytes: 2638763488, sha256: Some("bbbef13230061a886adb0c38eecc84a4297ed8d965d3f014ac08f22f1c0f8658") },
        ] },
    ],
};

static SEED_AC_KOKORO_TTS_82M: AcSeedEntry = AcSeedEntry {
    id: "ac:kokoro_tts/82m",
    name: "Kokoro 82M",
    description: Some("Kokoro 82M multilingual text-to-speech with 54 preset voices, optimized native CPU inference, and shared eSpeak-ng phonemization."),
    family: "kokoro_tts",
    variant: "82m",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en-us", "en-gb", "es", "fr-fr", "hi", "it", "ja", "pt-br", "zh"],
    tasks: &["tts"],
    modes: &["offline", "streaming"],
    requires: &["built_in_voices", "long_form"],
    voices: &[],
    default_package: "KOKORO_82M_Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "KOKORO_82M_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Kokoro-82M-GGUF/kokoro-82m-q8_0.gguf", install_as: "kokoro-82m-q8_0.gguf", bytes: 189550976, sha256: Some("9a4ca6176460cdc8c7845b804c0bbe85a4791ee3ffff568a3fdadbb708c63f47") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Kokoro-82M-GGUF/kokoro-82m-bf16.gguf", install_as: "kokoro-82m-bf16.gguf", bytes: 211956384, sha256: Some("0d2c2afac39b0ff01fb20b5633a6a5543735e612942b3af571424502b9c2dfaa") },
        ] },
        AcSeedPkg { key: "KOKORO_82M_MULTILINGUAL_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Kokoro-82M-GGUF/kokoro-82m-multilingual-q8_0.gguf", install_as: "kokoro-82m-multilingual-q8_0.gguf", bytes: 932617696, sha256: Some("c6864b5b66e94c83b94c45ad71f6cd1a445f25db19cfc0e59de28c694424ab18") },
        ] },
    ],
};

static SEED_AC_KUGELAUDIO: AcSeedEntry = AcSeedEntry {
    id: "ac:kugelaudio",
    name: "KugelAudio-0-Open",
    description: Some("KugelAudio text-to-speech with preset voices, optional acoustic-encoder reference-audio cloning, and incremental output."),
    family: "kugelaudio",
    variant: "kugelaudio",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "de", "fr", "es", "it", "pt", "nl", "pl", "ru", "uk", "cs", "ro", "hu", "sv", "da", "fi", "no", "el", "bg", "sk", "hr", "sr", "tr"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["long_form", "speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "KugelAudio-0-Open-GGUF/kugelaudio-0-open-bf16.gguf", install_as: "kugelaudio-0-open-bf16.gguf", bytes: 17290741122, sha256: Some("926fa2e9c527f7949e6ac30fdc71ae85f826bbfd90c9bafb0daf50113867f56e") },
        ] },
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "KugelAudio-0-Open-GGUF/kugelaudio-0-open-q8_0.gguf", install_as: "kugelaudio-0-open-q8_0.gguf", bytes: 9752398658, sha256: Some("9cff404eeafed33ac419f855002fa5fc6f6ef719f160b6fe333095b9cfb5be52") },
        ] },
        AcSeedPkg { key: "Q4_K", quant: "Q4_K", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "KugelAudio-0-Open-GGUF/kugelaudio-0-open-q4_k.gguf", install_as: "kugelaudio-0-open-q4_k.gguf", bytes: 5732997442, sha256: Some("38a79cf4ffdcdeed69dc05d6350fc88042f951f952924799f59a0b93bc3895e9") },
        ] },
    ],
};

static SEED_AC_LIBRA_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:libra_tts",
    name: "Libra-TTS",
    description: Some("Libra-TTS preset-voice synthesis in 16 languages with speaking styles."),
    family: "libra_tts",
    variant: "libra_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "zh", "ja", "ko", "de", "fr", "es", "it", "pt", "ru", "ar", "hi", "pa", "bn", "ur", "id"],
    tasks: &["tts"],
    modes: &["offline", "streaming"],
    requires: &["built_in_voices", "style_control", "long_form"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Libra-TTS-GGUF/libra-tts-q8_0.gguf", install_as: "libra-tts-q8_0.gguf", bytes: 761771616, sha256: Some("3e6cf66008bae1bd03ac70131300d024cb300051dbed81649e028efa9d1fc740") },
        ] },
        AcSeedPkg { key: "F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Libra-TTS-GGUF/libra-tts-f16.gguf", install_as: "libra-tts-f16.gguf", bytes: 999421536, sha256: Some("71ff8a8bae0aaa695440bd2357f12e9e5590fe81796edcd79a9a23143679a48e") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Libra-TTS-GGUF/libra-tts-bf16.gguf", install_as: "libra-tts-bf16.gguf", bytes: 999421536, sha256: Some("8385c9f341f1493c8335404e7eede5a769dfdd74b572f73b73f40de317d370ca") },
        ] },
    ],
};

static SEED_AC_M5_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:m5_tts",
    name: "M5-TTS",
    description: Some("Multilingual autoregressive speech synthesis and reference-audio voice cloning with a Qwen3 speech codec."),
    family: "m5_tts",
    variant: "m5_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "yue", "zh-Sichuan", "en", "de", "fr", "ja", "ko"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["built_in_voices", "long_form", "speaker_reference"],
    voices: &[],
    default_package: "50M_VOICECLONE_F16",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "50M_VOICECLONE_F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "M5-TTS-GGUF/m5-tts-50m-voiceclone-f16.gguf", install_as: "m5-tts-50m-voiceclone-f16.gguf", bytes: 999954592, sha256: Some("76398743dd15a631ed80cad7fcf930c86c7c4c0f473a1846db45d330fc769779") },
        ] },
        AcSeedPkg { key: "50M_VOICECLONE_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "M5-TTS-GGUF/m5-tts-50m-voiceclone-q8_0.gguf", install_as: "m5-tts-50m-voiceclone-q8_0.gguf", bytes: 938615872, sha256: Some("2bd57e769d1532789ee945c81ffe98a9829b8c9f120463584a45722cf60002f8") },
        ] },
        AcSeedPkg { key: "50M_CUSTOMVOICE_F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "M5-TTS-GGUF/m5-tts-50m-customvoice-f16.gguf", install_as: "m5-tts-50m-customvoice-f16.gguf", bytes: 999955584, sha256: Some("7bbb5d13505a37ac1a8dc940fe9e1b50ad5d1997644e8fda3d3810954b3177f4") },
        ] },
        AcSeedPkg { key: "50M_CUSTOMVOICE_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "M5-TTS-GGUF/m5-tts-50m-customvoice-q8_0.gguf", install_as: "m5-tts-50m-customvoice-q8_0.gguf", bytes: 938645536, sha256: Some("e73662b226ffcb3493e6d627fcdc6b53ee43d965e48e5490f99b7dd6c1fd82aa") },
        ] },
    ],
};

static SEED_AC_MAGPIE_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:magpie_tts",
    name: "MagpieTTS Multilingual 357M",
    description: Some("NVIDIA MagpieTTS is a multilingual neural text-to-speech model that generates NanoCodec audio tokens from text using baked speaker context embeddings, a decoder-only transformer, and an autoregressive local transformer before decoding the tokens to waveform audio."),
    family: "magpie_tts",
    variant: "magpie_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["ar-AE", "ar-MSA", "ar-SA", "de", "en", "es", "fr", "hi", "it", "ko", "pt-BR", "vi", "zh"],
    tasks: &["tts"],
    modes: &["offline"],
    requires: &["long_form"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MagpieTTS-Multilingual-357M-GGUF/magpie-tts-multilingual-357m-orig.gguf", install_as: "magpie-tts-multilingual-357m-orig.gguf", bytes: 1912137280, sha256: Some("3ed26e41e19ec0b47249e31859fe2f29b2c9a5b0cd6f518c0c27782de575096f") },
        ] },
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MagpieTTS-Multilingual-357M-GGUF/magpie-tts-multilingual-357m-q8_0.gguf", install_as: "magpie-tts-multilingual-357m-q8_0.gguf", bytes: 1562142912, sha256: Some("c762503a80f9af75db33379763b923c5c8a00ca79374e1e0d4051e6d68151377") },
        ] },
    ],
};

static SEED_AC_MAYA1: AcSeedEntry = AcSeedEntry {
    id: "ac:maya1",
    name: "Maya1",
    description: Some("Maya Research's 3B expressive English text-to-speech model with natural-language voice design and inline emotion control."),
    family: "maya1",
    variant: "maya1",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en"],
    tasks: &["tts", "design"],
    modes: &["offline"],
    requires: &["voice_design", "emotion_control", "long_form"],
    voices: &[],
    default_package: "ORIG",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Maya1-GGUF/maya1-orig.gguf", install_as: "maya1-orig.gguf", bytes: 6682824288, sha256: Some("52b3d12ec44bd484cad61a3630dfd4645c70e124c7f285f714c484b1a4b7e390") },
        ] },
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Maya1-GGUF/maya1-q8_0.gguf", install_as: "maya1-q8_0.gguf", bytes: 4040216160, sha256: Some("559703c4b31fa93f7092c6c8c76723b9584c1ec2644083c9ff17f8ab14d10a58") },
        ] },
    ],
};

static SEED_AC_MINIMAX_H3: AcSeedEntry = AcSeedEntry {
    id: "ac:minimax_h3",
    name: "MiniMax-H3",
    description: Some("MiniMax-H3 text-to-audio/video generation through the official T2VA pipeline: Qwen3-VL text conditioning, joint audio/video DiT denoising, and MiniMax-H3 audio/video VAE decode."),
    family: "minimax_h3",
    variant: "minimax_h3",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["auto"],
    tasks: &["tts", "music", "sfx"],
    modes: &["offline"],
    requires: &["style_control", "multi_speaker", "instrumental", "prompt_generation"],
    voices: &[],
    default_package: "Q4_K",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q4_K", quant: "Q4_K", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/configuration.json", install_as: "configuration.json", bytes: 34, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/chat_template.json", install_as: "FL2VA/processor/chat_template.json", bytes: 5499, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/merges.txt", install_as: "FL2VA/processor/merges.txt", bytes: 1671839, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/preprocessor_config.json", install_as: "FL2VA/processor/preprocessor_config.json", bytes: 390, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/tokenizer.json", install_as: "FL2VA/processor/tokenizer.json", bytes: 7032403, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/tokenizer_config.json", install_as: "FL2VA/processor/tokenizer_config.json", bytes: 11003, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/video_preprocessor_config.json", install_as: "FL2VA/processor/video_preprocessor_config.json", bytes: 385, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/vocab.json", install_as: "FL2VA/processor/vocab.json", bytes: 2776833, sha256: None },
            AcSeedFile { role: "component", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/text_encoder_q4_k.gguf", install_as: "text_encoder_q4_k.gguf", bytes: 15270376000, sha256: Some("82985a5b59d83ab20cd5ba66195a1af380d9b66c76211e3bda9292a95830e55b") },
            AcSeedFile { role: "component", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/dit.gguf", install_as: "dit.gguf", bytes: 15502530720, sha256: Some("f122a03b9e04a837889504a6612e7d4acbfa85ac648405726b8e49e5fbdadd0c") },
            AcSeedFile { role: "component", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/audio_vae_folded_f16.gguf", install_as: "audio_vae_folded_f16.gguf", bytes: 284562816, sha256: Some("8b7ddc1acb542d5168bf0944890f27f57e32b46e1c7f5918b0ca35a7e85bca05") },
            AcSeedFile { role: "component", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/video_vae.gguf", install_as: "video_vae.gguf", bytes: 1374245472, sha256: Some("5e98a348d9d9357af7b32625a4bc43e7df85aab4236b1ba14635f8d724c27e24") },
        ] },
        AcSeedPkg { key: "Q4_K_INT8_DIT", quant: "Q4_K", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/configuration.json", install_as: "configuration.json", bytes: 34, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/chat_template.json", install_as: "FL2VA/processor/chat_template.json", bytes: 5499, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/merges.txt", install_as: "FL2VA/processor/merges.txt", bytes: 1671839, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/preprocessor_config.json", install_as: "FL2VA/processor/preprocessor_config.json", bytes: 390, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/tokenizer.json", install_as: "FL2VA/processor/tokenizer.json", bytes: 7032403, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/tokenizer_config.json", install_as: "FL2VA/processor/tokenizer_config.json", bytes: 11003, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/video_preprocessor_config.json", install_as: "FL2VA/processor/video_preprocessor_config.json", bytes: 385, sha256: None },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/FL2VA/processor/vocab.json", install_as: "FL2VA/processor/vocab.json", bytes: 2776833, sha256: None },
            AcSeedFile { role: "component", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/text_encoder_q4_k.gguf", install_as: "text_encoder_q4_k.gguf", bytes: 15270376000, sha256: Some("82985a5b59d83ab20cd5ba66195a1af380d9b66c76211e3bda9292a95830e55b") },
            AcSeedFile { role: "component", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/dit_int8.gguf", install_as: "dit_int8.gguf", bytes: 17422742976, sha256: Some("f2d215dc5cdc5ce0473aaded27731770f83ec67a6bd9806815f74eff8769a503") },
            AcSeedFile { role: "component", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/audio_vae_folded_f16.gguf", install_as: "audio_vae_folded_f16.gguf", bytes: 284562816, sha256: Some("8b7ddc1acb542d5168bf0944890f27f57e32b46e1c7f5918b0ca35a7e85bca05") },
            AcSeedFile { role: "component", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MiniMax-H3-Q4-GGUF/video_vae.gguf", install_as: "video_vae.gguf", bytes: 1374245472, sha256: Some("5e98a348d9d9357af7b32625a4bc43e7df85aab4236b1ba14635f8d724c27e24") },
        ] },
    ],
};

static SEED_AC_MIOTTS: AcSeedEntry = AcSeedEntry {
    id: "ac:miotts",
    name: "MioTTS",
    description: Some("Lightweight LLM-based English and Japanese TTS family built on MioCodec, supporting low-latency speech generation and zero-shot voice cloning from short reference audio."),
    family: "miotts",
    variant: "miotts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "ja"],
    tasks: &["tts", "clone"],
    modes: &["offline"],
    requires: &["speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MioTTS-1.7B-GGUF/miotts-1.7b-q8_0.gguf", install_as: "miotts-1.7b-q8_0.gguf", bytes: 2197332000, sha256: Some("14ec51c59de3c451a0955eed04ba42eab20c8261ae2259674db0934931e66d0a") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MioTTS-1.7B-GGUF/miotts-1.7b-bf16.gguf", install_as: "miotts-1.7b-bf16.gguf", bytes: 3518537760, sha256: Some("fa1accea1be2e697d5856e3f06e94b1d849f61f90b5f359507934295acf8fca7") },
        ] },
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MioTTS-1.7B-GGUF/miotts-1.7b-orig.gguf", install_as: "miotts-1.7b-orig.gguf", bytes: 3518537760, sha256: Some("0f06a3ac49471027faee2c12987da8f074ab29643f0f6a68cdb7fd065b7655df") },
        ] },
    ],
};

static SEED_AC_MOSS_TTS_LOCAL: AcSeedEntry = AcSeedEntry {
    id: "ac:moss_tts_local",
    name: "MOSS-TTS-Local",
    description: Some("Flagship MOSS-TTS model for high-fidelity 31-language and code-switched speech, zero-shot voice cloning, long-form generation, and fine-grained Pinyin, phoneme, and duration control."),
    family: "moss_tts_local",
    variant: "moss_tts_local",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["ar", "cs", "da", "de", "el", "en", "es", "fa", "fi", "fr", "he", "hi", "hu", "it", "ja", "ko", "mk", "ms", "nl", "pl", "pt", "ro", "ru", "sv", "sw", "th", "tl", "tr", "vi", "yue", "zh"],
    tasks: &["tts", "clone"],
    modes: &["offline"],
    requires: &["speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MOSS-TTS-Local-v1.5-GGUF/moss-tts-local-v1.5-q8_0.gguf", install_as: "moss-tts-local-v1.5-q8_0.gguf", bytes: 7512224256, sha256: Some("d465210814e60cc09224b33bf272bde519c871dda76997a8c17aed4878d1ba9a") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MOSS-TTS-Local-v1.5-GGUF/moss-tts-local-v1.5-bf16.gguf", install_as: "moss-tts-local-v1.5-bf16.gguf", bytes: 13367800768, sha256: Some("293d590dcf8c01686762af605cdc11b7aade5e328ea2b091150e09839794d57f") },
        ] },
    ],
};

static SEED_AC_MOSS_TTS_NANO: AcSeedEntry = AcSeedEntry {
    id: "ac:moss_tts_nano",
    name: "MOSS-TTS-Nano",
    description: Some("Compact deployment-first MOSS-TTS model for real-time multilingual speech generation, lightweight integration, and zero-shot voice cloning."),
    family: "moss_tts_nano",
    variant: "moss_tts_nano",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["ar", "cs", "da", "de", "el", "en", "es", "fa", "fr", "hu", "it", "ja", "ko", "pl", "pt", "ru", "sv", "tr", "zh"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MOSS-TTS-Nano-100M-GGUF/moss-tts-nano-100m-q8_0.gguf", install_as: "moss-tts-nano-100m-q8_0.gguf", bytes: 193343328, sha256: Some("823b0de64f01f1ee9a168356c1199be500d71ec2f769f0183b416c9e6dbc0abc") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "MOSS-TTS-Nano-100M-GGUF/moss-tts-nano-100m-bf16.gguf", install_as: "moss-tts-nano-100m-bf16.gguf", bytes: 332428384, sha256: Some("ea44b602f3fbd6e18d505c48533035bf2db604e929117abcd05d2d77b8f786c8") },
        ] },
    ],
};

static SEED_AC_NEUTTS: AcSeedEntry = AcSeedEntry {
    id: "ac:neutts",
    name: "NeuTTS",
    description: Some("NeuTTS is an English text-to-speech family from Neuphonic. The current 2E package uses a Qwen3-style autoregressive speech-token backbone, NeuCodec waveform decoding, built-in speaker prompts, and emotion-token control."),
    family: "neutts",
    variant: "neutts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en"],
    tasks: &["tts"],
    modes: &["offline", "streaming"],
    requires: &["built_in_voices", "emotion_control", "long_form"],
    voices: &[],
    default_package: "ORIG",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "NeuTTS-2E-GGUF/neutts-2e-orig.gguf", install_as: "neutts-2e-orig.gguf", bytes: 3016181288, sha256: Some("fb1b437f6ae9ba005930a38977573f994bc08290f3b16ee6ca99028a2aeb402d") },
        ] },
    ],
};

static SEED_AC_OMNIVOICE: AcSeedEntry = AcSeedEntry {
    id: "ac:omnivoice",
    name: "OmniVoice",
    description: Some("Massively multilingual zero-shot TTS model from k2-fsa for 600+ languages, supporting short-reference voice cloning, attribute-based voice design, pronunciation controls, and nonverbal tags."),
    family: "omnivoice",
    variant: "omnivoice",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["600+ languages"],
    tasks: &["tts", "clone", "design"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference", "voice_design"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "OmniVoice-GGUF/omnivoice-q8_0.gguf", install_as: "omnivoice-q8_0.gguf", bytes: 1350296096, sha256: Some("0e5a721edd1b08d9067ef66f40ded609a6b14f5a8445c703f9869736cabd350a") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "OmniVoice-GGUF/omnivoice-bf16.gguf", install_as: "omnivoice-bf16.gguf", bytes: 1639556288, sha256: Some("a5e0b148274f1bd719dd9e30b2d400671e587b0457a9c7e8840cfe7be94c5b62") },
        ] },
        AcSeedPkg { key: "F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "OmniVoice-GGUF/omnivoice-f16.gguf", install_as: "omnivoice-f16.gguf", bytes: 1639556448, sha256: Some("cec92925cddef7d8ef33a462155b268a662a15a9ebd40cb5a284ccc1179d6a08") },
        ] },
    ],
};

static SEED_AC_PERSONAPLEX: AcSeedEntry = AcSeedEntry {
    id: "ac:personaplex",
    name: "PersonaPlex",
    description: Some("PersonaPlex is a Moshi-style full-duplex speech-to-speech conversational model with Mimi audio tokenization, packaged speaker/persona prompts, streaming audio input, text generation, and generated assistant speech."),
    family: "personaplex",
    variant: "personaplex",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en"],
    tasks: &["s2s"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference"],
    voices: &[],
    default_package: "Q4_K",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q4_K", quant: "Q4_K", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PersonaPlex-GGUF/personaplex-7b-v1-q4_k.gguf", install_as: "personaplex-7b-v1-q4_k.gguf", bytes: 7860681248, sha256: Some("257347f65ed2cf563d44499144636f7999a78fe9547c27b5eb057b4ce9cc3665") },
        ] },
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PersonaPlex-GGUF/personaplex-7b-v1-q8_0.gguf", install_as: "personaplex-7b-v1-q8_0.gguf", bytes: 10944018976, sha256: Some("0a2263ceacd820450cb825b8063c8dd29d565a3fbd7e7ced2290a58a4286c73b") },
        ] },
    ],
};

static SEED_AC_PIPER_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:piper_tts",
    name: "Piper TTS",
    description: Some("Native VITS inference for Piper text-to-speech voices using the shared eSpeak-ng frontend."),
    family: "piper_tts",
    variant: "piper_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en"],
    tasks: &["tts"],
    modes: &["offline"],
    requires: &["long_form"],
    voices: &[],
    default_package: "ORIG",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Piper-TTS-GGUF/piper-en-us-lessac-medium-orig.gguf", install_as: "piper-en-us-lessac-medium-orig.gguf", bytes: 62662016, sha256: Some("12432fab389024e7f839fbc0d989afba46e74bf0d2fa75495642b3ae44a4b093") },
        ] },
    ],
};

static SEED_AC_PLAPRE: AcSeedEntry = AcSeedEntry {
    id: "ac:plapre",
    name: "Plapre 3",
    description: Some("Danish speech synthesis with a Llama autoregressive decoder and Kanade audio codec. Streaming emits completed text chunks, not incremental codec frames."),
    family: "plapre",
    variant: "plapre",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["da"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["long_form", "speaker_reference", "built_in_voices"],
    voices: &[],
    default_package: "BF16",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Plapre-3-GGUF/plapre-3-bf16.gguf", install_as: "plapre-3-bf16.gguf", bytes: 1145069888, sha256: Some("8baa6069d5cd81bc01bfc039bfcb7c4b7406e659157b3c768fa2bc839fdfc9a1") },
        ] },
        AcSeedPkg { key: "F32", quant: "F32", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Plapre-3-GGUF/plapre-3-f32.gguf", install_as: "plapre-3-f32.gguf", bytes: 2284552288, sha256: Some("fd320031dbb46efa91541044a0e484e4be1dba5e0cfa657bcc75a914ec7b9e60") },
        ] },
    ],
};

static SEED_AC_POCKET_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:pocket_tts",
    name: "PocketTTS",
    description: Some("Kyutai 100M-parameter CPU-friendly TTS package set for real-time local synthesis and small-footprint voice cloning in English, French, German, Italian, Portuguese, and Spanish, plus Greek from the community fine-tune myned-ai/pocket-tts-greek."),
    family: "pocket_tts",
    variant: "pocket_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "fr", "de", "it", "pt", "es", "el"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference"],
    voices: &[],
    default_package: "ENGLISH_Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "ENGLISH_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/english/pocket-tts-english-q8_0.gguf", install_as: "pocket-tts-english-q8_0.gguf", bytes: 127867968, sha256: Some("3f71cf6a51f93c2f2e554e98970a3f49fb9a98d0c64bed5a815e65be3d2ff588") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/english/embeddings/alba.safetensors", install_as: "embeddings/alba.safetensors", bytes: 6194424, sha256: Some("69c32db63ca56843d994f81f343f62e0bf2d73f7e4c9bc73e44bb1110b1d8845") },
        ] },
        AcSeedPkg { key: "ENGLISH_BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/english/pocket-tts-english-bf16.gguf", install_as: "pocket-tts-english-bf16.gguf", bytes: 219107328, sha256: Some("24ab011c231ea33e7e8b88453c8faec02cdeb37c9b62dbb946ec5c806ec35902") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/english/embeddings/alba.safetensors", install_as: "embeddings/alba.safetensors", bytes: 6194424, sha256: Some("69c32db63ca56843d994f81f343f62e0bf2d73f7e4c9bc73e44bb1110b1d8845") },
        ] },
        AcSeedPkg { key: "FRENCH_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/french/pocket-tts-french-q8_0.gguf", install_as: "pocket-tts-french-q8_0.gguf", bytes: 128117408, sha256: Some("ae7e6d536c20245d216a7ec9404124cf67f913380bf41a6380c55d6ca9dbaef5") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/french/embeddings/cosette.safetensors", install_as: "embeddings/cosette.safetensors", bytes: 6244152, sha256: Some("e3c3d60c8c494592f03b2e9b1e963a90b6953229b78d6f6889898066129ebc89") },
        ] },
        AcSeedPkg { key: "FRENCH_BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/french/pocket-tts-french-bf16.gguf", install_as: "pocket-tts-french-bf16.gguf", bytes: 219356768, sha256: Some("f7b197184e36d9f744fbc3e224e685de8fc977ab748e3612732a8706e9096541") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/french/embeddings/cosette.safetensors", install_as: "embeddings/cosette.safetensors", bytes: 6244152, sha256: Some("e3c3d60c8c494592f03b2e9b1e963a90b6953229b78d6f6889898066129ebc89") },
        ] },
        AcSeedPkg { key: "GERMAN_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/german/pocket-tts-german-q8_0.gguf", install_as: "pocket-tts-german-q8_0.gguf", bytes: 127868448, sha256: Some("d99a966c42026dbe119863ad8a8c96ddd3c8d2e800dfe2ab75a0caa579293268") },
        ] },
        AcSeedPkg { key: "GERMAN_BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/german/pocket-tts-german-bf16.gguf", install_as: "pocket-tts-german-bf16.gguf", bytes: 219107808, sha256: Some("e8b47c42f9c377eed09ad6d3e4e35031ca35dbc69ef55992c2cabafbc24885c6") },
        ] },
        AcSeedPkg { key: "ITALIAN_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/italian/pocket-tts-italian-q8_0.gguf", install_as: "pocket-tts-italian-q8_0.gguf", bytes: 127868704, sha256: Some("aa25eb6c0d73fa90a26c07ed5453f44c321ff483b33e96e5c3693b6f76ef9149") },
        ] },
        AcSeedPkg { key: "ITALIAN_BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/italian/pocket-tts-italian-bf16.gguf", install_as: "pocket-tts-italian-bf16.gguf", bytes: 219108064, sha256: Some("853805d9b7fe25d33ecdc609dc62686d2df88f2ac1041a8009c4ca1bdfb4d51d") },
        ] },
        AcSeedPkg { key: "PORTUGUESE_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/portuguese/pocket-tts-portuguese-q8_0.gguf", install_as: "pocket-tts-portuguese-q8_0.gguf", bytes: 127869632, sha256: Some("e6e76fde1770586b11fab5a7d4fa07006d911098718991e242ca6006bd0513cd") },
        ] },
        AcSeedPkg { key: "PORTUGUESE_BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/portuguese/pocket-tts-portuguese-bf16.gguf", install_as: "pocket-tts-portuguese-bf16.gguf", bytes: 219108992, sha256: Some("0ba1e195f8225299218ee8a731457e3121fa171b0f6135bcc8afc43ff96faa46") },
        ] },
        AcSeedPkg { key: "SPANISH_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/spanish/pocket-tts-spanish-q8_0.gguf", install_as: "pocket-tts-spanish-q8_0.gguf", bytes: 127869504, sha256: Some("d2645064c191d0b9b8daf6d24d2b8a310d89f694c9b3523c1258bc9455adcaff") },
        ] },
        AcSeedPkg { key: "SPANISH_BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/spanish/pocket-tts-spanish-bf16.gguf", install_as: "pocket-tts-spanish-bf16.gguf", bytes: 219108864, sha256: Some("aefafb0186b16847aa184c28d2bf0310ccb5999f1fde98c416786b268fa8d232") },
        ] },
        AcSeedPkg { key: "GREEK_Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/greek/pocket-tts-greek-q8_0.gguf", install_as: "pocket-tts-greek-q8_0.gguf", bytes: 127886080, sha256: Some("4ca2f9f35d2f74c5b271df3b51607090f19ac271b9fb33b05234116d85a390c5") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/greek/embeddings/eleni.safetensors", install_as: "embeddings/eleni.safetensors", bytes: 9192760, sha256: Some("8597b99e4435645ba371d988e6f04709bfdb831a217bcb5a7ca04e8f5d1ddadc") },
        ] },
        AcSeedPkg { key: "GREEK_BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/greek/pocket-tts-greek-bf16.gguf", install_as: "pocket-tts-greek-bf16.gguf", bytes: 219125408, sha256: Some("75af38744f37196317145a653fcb465ed345996433c96007641f9a5c7db1dd68") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-GGUF/greek/embeddings/eleni.safetensors", install_as: "embeddings/eleni.safetensors", bytes: 9192760, sha256: Some("8597b99e4435645ba371d988e6f04709bfdb831a217bcb5a7ca04e8f5d1ddadc") },
        ] },
    ],
};

static SEED_AC_POCKET_TTS_SMALL: AcSeedEntry = AcSeedEntry {
    id: "ac:pocket_tts_small",
    name: "PocketTTS Small",
    description: Some("English PocketTTS Small 18m, 7m, and 2m models, with regular and ReFL variants, for text-to-speech and voice cloning."),
    family: "pocket_tts_small",
    variant: "pocket_tts_small",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference"],
    voices: &[],
    default_package: "ENGLISH_18M_REFL_F32",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "ENGLISH_18M_REFL_F32", quant: "F32", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-18m-refl/english-18m-refl-f32.gguf", install_as: "english-18m-refl-f32.gguf", bytes: 111809536, sha256: Some("f19bbf172c443ce63aaf22ce2d2fbabf45726cc48694c3c4904e8ec4a8661a3c") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-18m-refl/embeddings/alba.safetensors", install_as: "embeddings/alba.safetensors", bytes: 4163992, sha256: Some("e1aa12e17245952e044853867deef5e77ec4474df119cbeefa4ed2a3d878a7b1") },
        ] },
        AcSeedPkg { key: "ENGLISH_18M_F32", quant: "F32", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-18m/english-18m-f32.gguf", install_as: "english-18m-f32.gguf", bytes: 111809536, sha256: Some("d66ba8fa4cce2c12901a46a93ead2785ea5e6ac689e6127ffec14c41c17b8031") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-18m/embeddings/alba.safetensors", install_as: "embeddings/alba.safetensors", bytes: 4163992, sha256: Some("11554cbe9f3d3a3e10722932df9952bb44928e534f7af3200524659166b5627a") },
        ] },
        AcSeedPkg { key: "ENGLISH_7M_REFL_F32", quant: "F32", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-7m-refl/english-7m-refl-f32.gguf", install_as: "english-7m-refl-f32.gguf", bytes: 66564096, sha256: Some("43aabac6b8778d7ae2d41cf5a22068119cdf05e80710815510a2b188ead82913") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-7m-refl/embeddings/alba.safetensors", install_as: "embeddings/alba.safetensors", bytes: 1042832, sha256: Some("2132e156c08f57779a694bb4b57174b1dd8dd1ccb414e8d8df090a648fac13cd") },
        ] },
        AcSeedPkg { key: "ENGLISH_7M_F32", quant: "F32", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-7m/english-7m-f32.gguf", install_as: "english-7m-f32.gguf", bytes: 66564096, sha256: Some("e58b4a0643b5b9b61b6bd1c9caf1bfb1fb0f457c46534d32cd5ff798296cb2e1") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-7m/embeddings/alba.safetensors", install_as: "embeddings/alba.safetensors", bytes: 1042832, sha256: Some("fef27ae7a34132e88c81090316145671362da386ab4e5c6b048e5d16800d746b") },
        ] },
        AcSeedPkg { key: "ENGLISH_2M_REFL_F32", quant: "F32", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-2m-refl/english-2m-refl-f32.gguf", install_as: "english-2m-refl-f32.gguf", bytes: 46792352, sha256: Some("aaa47812c03c0de62811fe4abbaaa43718741e911e7dd20bf25f190a0065a5e5") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-2m-refl/embeddings/alba.safetensors", install_as: "embeddings/alba.safetensors", bytes: 522632, sha256: Some("ac4d7735dc6b5d0591400660a23e9eace974aa1f4085a5be4a8ea2ddfc4ecce8") },
        ] },
        AcSeedPkg { key: "ENGLISH_2M_F32", quant: "F32", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-2m/english-2m-f32.gguf", install_as: "english-2m-f32.gguf", bytes: 46792352, sha256: Some("107e012237171ca2aa4c940818da7db34fc25657eeec95cf5e2db5830a426614") },
            AcSeedFile { role: "sidecar", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "PocketTTS-Small-GGUF/english-2m/embeddings/alba.safetensors", install_as: "embeddings/alba.safetensors", bytes: 522632, sha256: Some("3f561ebfdb6670e89b441bcdf35b3e86e25a620dfaa4eaf5637a63833d367b7c") },
        ] },
    ],
};

static SEED_AC_SUPERTONIC_3: AcSeedEntry = AcSeedEntry {
    id: "ac:supertonic/3",
    name: "Supertonic 3",
    description: Some("Supertone on-device TTS model designed for fast local speech synthesis across 31 languages, with preset voices and compact deployment for browser, mobile, and desktop applications."),
    family: "supertonic",
    variant: "3",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "ko", "ja", "ar", "bg", "cs", "da", "de", "el", "es", "et", "fi", "fr", "hi", "hr", "hu", "id", "it", "lt", "lv", "nl", "pl", "pt", "ro", "ru", "sk", "sl", "sv", "tr", "uk", "vi"],
    tasks: &["tts"],
    modes: &["offline", "streaming"],
    requires: &["built_in_voices", "long_form"],
    voices: &[],
    default_package: "ORIG",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Supertonic-3-GGUF/supertonic-3-q8_0.gguf", install_as: "supertonic-3-q8_0.gguf", bytes: 454076228, sha256: Some("9edd05cf92feab49c6b29721d14c86566459dca7f4a6eeb99306372cdce03697") },
        ] },
        AcSeedPkg { key: "F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Supertonic-3-GGUF/supertonic-3-f16.gguf", install_as: "supertonic-3-f16.gguf", bytes: 312785732, sha256: Some("7a44c47d1f387e4fb163e2eed9615b58470c77e26ac8b2b1a6be49dfb8670899") },
        ] },
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Supertonic-3-GGUF/supertonic-3-orig.gguf", install_as: "supertonic-3-orig.gguf", bytes: 454076228, sha256: Some("ceede06706a11590dd055220152b44c37a5fb8ac33bb61e19a334e5258901b09") },
        ] },
    ],
};

static SEED_AC_VEVO2: AcSeedEntry = AcSeedEntry {
    id: "ac:vevo2",
    name: "Vevo2",
    description: Some("Unified controllable framework for English and Chinese speech and singing voice generation, voice conversion, and editing, with tokenizers that disentangle content, prosody, melody, style, and timbre."),
    family: "vevo2",
    variant: "vevo2",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "zh"],
    tasks: &["tts", "music", "vc", "edit", "svc", "s2s"],
    modes: &["offline"],
    requires: &["lyrics", "speaker_reference", "singing", "prompt_editing"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Vevo2-GGUF/vevo2-q8_0.gguf", install_as: "vevo2-q8_0.gguf", bytes: 3242129792, sha256: Some("881434e73b98e2d3ac94951f26488b5dc5d60f365d9980324a70055dfbffd1ef") },
        ] },
        AcSeedPkg { key: "F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Vevo2-GGUF/vevo2-f16.gguf", install_as: "vevo2-f16.gguf", bytes: 5021117120, sha256: Some("6cb7111e4ad1ae04b4272c458b6413a6938706b21bbad4804e1caf4cfb56bd87") },
        ] },
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Vevo2-GGUF/vevo2-orig.gguf", install_as: "vevo2-orig.gguf", bytes: 7449620480, sha256: Some("d8d298527b99fdde952f46974cf06c346a8bc7a0e48f2499add6efd9bbb0c31f") },
        ] },
    ],
};

static SEED_AC_VIBEVOICE: AcSeedEntry = AcSeedEntry {
    id: "ac:vibevoice",
    name: "VibeVoice",
    description: Some("Microsoft long-form multi-speaker TTS model for expressive conversational audio such as podcasts, supporting up to 90 minutes of speech with as many as four speakers."),
    family: "vibevoice",
    variant: "vibevoice",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "zh"],
    tasks: &["tts"],
    modes: &["offline", "streaming"],
    requires: &["multi_speaker", "long_form"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "VibeVoice-1.5B-GGUF/vibevoice-1.5b-q8_0.gguf", install_as: "vibevoice-1.5b-q8_0.gguf", bytes: 3224706114, sha256: Some("e9ca80a31ffe7e4726fcad9798ba10ba1e514d89174fd48ea548d21022e0e6f8") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "VibeVoice-1.5B-GGUF/vibevoice-1.5b-bf16.gguf", install_as: "vibevoice-1.5b-bf16.gguf", bytes: 5420026434, sha256: Some("d851e2e972ff7def0729cc02da7b417bbe68ac6769594507ae78b4d3f414e1ac") },
        ] },
    ],
};

static SEED_AC_VOXCPM1: AcSeedEntry = AcSeedEntry {
    id: "ac:voxcpm1",
    name: "VoxCPM1",
    description: Some("OpenBMB VoxCPM 0.5B tokenizer-free TTS model supporting short-reference voice cloning and streaming output (16kHz)."),
    family: "voxcpm1",
    variant: "voxcpm1",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["zh", "en", "ja", "ko"],
    tasks: &["tts", "clone"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "VoxCPM1-GGUF/voxcpm-0.5b-q8_0-audiovae-f16.gguf", install_as: "voxcpm-0.5b-q8_0-audiovae-f16.gguf", bytes: 847888768, sha256: Some("c5cd54e0b011a1f5c43cce41f7deb24d2dfbd74b635fcc6b5229b57a4ec37d11") },
        ] },
    ],
};

static SEED_AC_VOXCPM2: AcSeedEntry = AcSeedEntry {
    id: "ac:voxcpm2",
    name: "VoxCPM2",
    description: Some("OpenBMB tokenizer-free TTS model supporting 30 languages and 9 Chinese dialects, with 48 kHz output, natural-language voice design, controllable short-reference voice cloning, and expressive style guidance."),
    family: "voxcpm2",
    variant: "voxcpm2",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["ar", "my", "zh", "zh dialects", "da", "nl", "en", "fi", "fr", "de", "el", "he", "hi", "id", "it", "ja", "km", "ko", "lo", "ms", "no", "pl", "pt", "ru", "es", "sw", "sv", "tl", "th", "tr", "vi"],
    tasks: &["tts", "clone", "design"],
    modes: &["offline", "streaming"],
    requires: &["speaker_reference", "voice_design"],
    voices: &[],
    default_package: "Q8_0",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "VoxCPM2-GGUF/voxcpm2-q8_0.gguf", install_as: "voxcpm2-q8_0.gguf", bytes: 2955007488, sha256: Some("8df1faf274e1bdeedef1fd9ddd6aba6632536f66f2e080991d2352af35ceef72") },
        ] },
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "VoxCPM2-GGUF/voxcpm2-bf16.gguf", install_as: "voxcpm2-bf16.gguf", bytes: 4772295296, sha256: Some("dc48028ebf08b9fd2456cbf5fa1ab52568d16660e34d0fa418c35e251ca1ecab") },
        ] },
        AcSeedPkg { key: "ORIG", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "VoxCPM2-GGUF/voxcpm2-orig.gguf", install_as: "voxcpm2-orig.gguf", bytes: 4960723200, sha256: Some("30dfeb1f74a8d7efb893ae625f3c4ec9651b2dd8c22d5e40dc08ced2aa9cac89") },
        ] },
        AcSeedPkg { key: "VOCALRENDER_PRO", quant: "ORIG", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "VoxCPM2-GGUF/finetune/vocalrender-pro-orig.gguf", install_as: "finetune/vocalrender-pro-orig.gguf", bytes: 9544158368, sha256: Some("1c9148d67d3df67a0b04a8dbf9201d61bb7cac346bbfc9650b42f9d387a3df05") },
        ] },
    ],
};

static SEED_AC_VOXMEL_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:voxmel_tts",
    name: "VoxMel",
    description: Some("Wavelet-factorized continuous autoregressive English and Mandarin speech synthesis and reference-audio voice cloning."),
    family: "voxmel_tts",
    variant: "voxmel_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "zh"],
    tasks: &["tts", "clone"],
    modes: &["offline"],
    requires: &["long_form", "speaker_reference"],
    voices: &[],
    default_package: "F16",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "F16", quant: "F16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "VoxMel-TTS-GGUF/voxmel-tts-0.6b-f16.gguf", install_as: "voxmel-tts-0.6b-f16.gguf", bytes: 1446350400, sha256: Some("05ca74a169db463a2b6557b2e81a237920ce58df38c47bc1e3c228d7613d1869") },
        ] },
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "VoxMel-TTS-GGUF/voxmel-tts-0.6b-q8_0.gguf", install_as: "voxmel-tts-0.6b-q8_0.gguf", bytes: 1039806112, sha256: Some("9d7288219258fc249b7d8f976d45d71a0423bfeaacb58d3768c82e94cb3d7acb") },
        ] },
    ],
};

static SEED_AC_VOXTRAL_TTS: AcSeedEntry = AcSeedEntry {
    id: "ac:voxtral_tts",
    name: "Voxtral 4B TTS",
    description: Some("Mistral's Ministral-based autoregressive and flow-matching TTS model with 20 embedded preset voices."),
    family: "voxtral_tts",
    variant: "voxtral_tts",
    revision: "3992b70f14da9eea86d85097c0105619177096c2",
    languages: &["en", "fr", "es", "de", "it", "pt", "nl", "ar", "hi"],
    tasks: &["tts"],
    modes: &["offline", "streaming"],
    requires: &["built_in_voices", "long_form"],
    voices: &[],
    default_package: "BF16",
    recommended_rank: None,
    recommended: false,
    packages: &[
        AcSeedPkg { key: "BF16", quant: "BF16", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Voxtral-4B-TTS-2603-GGUF/voxtral-4b-tts-2603-bf16.gguf", install_as: "voxtral-4b-tts-2603-bf16.gguf", bytes: 8030847808, sha256: Some("883f53bc9e54412110649f2725819c2453d871cc0f02d9dde1aaec495960081d") },
        ] },
        AcSeedPkg { key: "Q8_0", quant: "Q8_0", files: &[
            AcSeedFile { role: "model", repo: "audio-cpp/audio.cpp-gguf", revision: "3992b70f14da9eea86d85097c0105619177096c2", path: "Voxtral-4B-TTS-2603-GGUF/voxtral-4b-tts-2603-q8_0.gguf", install_as: "voxtral-4b-tts-2603-q8_0.gguf", bytes: 4722918208, sha256: Some("46eca2bfc66c89c415b66995d3544e91dea3320c93765ec0596f5c616354972d") },
        ] },
    ],
};

pub(super) static AC_TTS_SEEDS: &[&AcSeedEntry] = &[
    &SEED_AC_QWEN3_TTS_0_6B_BASE,
    &SEED_AC_QWEN3_TTS_0_6B_CUSTOMVOICE,
    &SEED_AC_QWEN3_TTS_1_7B_BASE,
    &SEED_AC_QWEN3_TTS_1_7B_CUSTOMVOICE,
    &SEED_AC_QWEN3_TTS_1_7B_VOICEDESIGN,
    &SEED_AC_BREEZE_TTS,
    &SEED_AC_CHATTERBOX,
    &SEED_AC_CHATTERBOX_TURBO,
    &SEED_AC_CONFUCIUS4_TTS,
    &SEED_AC_COSYVOICE3,
    &SEED_AC_DOTS_TTS,
    &SEED_AC_DRAMABOX,
    &SEED_AC_FIRERED_AUDIO,
    &SEED_AC_FIREREDTTS3,
    &SEED_AC_FISH_AUDIO,
    &SEED_AC_GRADIUM_PHONON,
    &SEED_AC_HIGGS_AUDIO_TTS,
    &SEED_AC_INDEX_TTS2_2,
    &SEED_AC_INDEX_TTS2_2_5,
    &SEED_AC_INFLECT_V2,
    &SEED_AC_IRODORI_TTS,
    &SEED_AC_IRODORI_TTS_V5,
    &SEED_AC_KALE_TTS,
    &SEED_AC_KITTEN_TTS,
    &SEED_AC_KITTEN_TTS2,
    &SEED_AC_KOKORO_TTS_82M,
    &SEED_AC_KUGELAUDIO,
    &SEED_AC_LIBRA_TTS,
    &SEED_AC_M5_TTS,
    &SEED_AC_MAGPIE_TTS,
    &SEED_AC_MAYA1,
    &SEED_AC_MINIMAX_H3,
    &SEED_AC_MIOTTS,
    &SEED_AC_MOSS_TTS_LOCAL,
    &SEED_AC_MOSS_TTS_NANO,
    &SEED_AC_NEUTTS,
    &SEED_AC_OMNIVOICE,
    &SEED_AC_PERSONAPLEX,
    &SEED_AC_PIPER_TTS,
    &SEED_AC_PLAPRE,
    &SEED_AC_POCKET_TTS,
    &SEED_AC_POCKET_TTS_SMALL,
    &SEED_AC_SUPERTONIC_3,
    &SEED_AC_VEVO2,
    &SEED_AC_VIBEVOICE,
    &SEED_AC_VOXCPM1,
    &SEED_AC_VOXCPM2,
    &SEED_AC_VOXMEL_TTS,
    &SEED_AC_VOXTRAL_TTS,
];
