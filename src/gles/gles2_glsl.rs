/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! GLSL ES 1.00 to desktop GLSL 3.30 Core source translator.
//!
//! Guest apps ship GLSL ES 1.00 shaders. The GL 3.3 Core backend cannot
//! compile that dialect, so the source is rewritten before it is handed to
//! `glShaderSource`:
//!
//! 1. Replace the version directive with `#version 330 core`.
//! 2. Drop extensions that are core functionality in GLSL 3.30.
//! 3. Rename the legacy stage interfaces: `attribute` becomes `in`,
//!    `varying` becomes `in` (fragment) or `out` (vertex).
//! 4. Rename the ES texture functions to their core equivalents, e.g.
//!    `texture2D` becomes `texture`.
//! 5. Replace `gl_FragColor`/`gl_FragData` with a declared fragment output.
//! 6. Keep `precision` statements: desktop GLSL 1.30 and later accept them.
//!
//! This is a port of the translator from HyperHLE-Reborn.

/// Translate ES shader source to the desktop core dialect.
///
/// `vertex` selects the vertex stage, which decides whether `varying` becomes
/// `out` or `in`, and whether the fragment output is declared.
pub fn translate_glsl_es_to_330(source: &str, vertex: bool) -> String {
    let mut body = String::with_capacity(source.len());
    let mut preamble_end = 0;
    let mut conditional_depth = 0_u32;
    let mut in_preamble = true;
    let mut source_version = "100";
    let mut output_name = "touchHLE_fragOutput".to_owned();
    while source.contains(&output_name) {
        output_name.push('_');
    }

    let mut fragment_color = false;
    let mut fragment_data = false;
    let mut block_comment = false;
    for line in source.lines() {
        // Skip only promoted extensions. Keep other directives in their
        // original conditional scope and let the host compiler handle them.
        if !block_comment {
            if let Some(directive) = line.trim_start().strip_prefix('#') {
                let mut words = directive
                    .split(|c: char| c.is_ascii_whitespace() || c == ':')
                    .filter(|word| !word.is_empty());
                match words.next() {
                    Some("version") => {
                        if words.next() == Some("300") {
                            source_version = "300";
                        }
                        body.push('\n');
                        continue;
                    }
                    Some("extension")
                        if matches!(
                            words.next(),
                            Some(
                                "GL_OES_standard_derivatives"
                                    | "GL_EXT_shader_texture_lod"
                                    | "GL_OES_texture_3D"
                                    | "GL_EXT_draw_buffers"
                                    | "GL_EXT_frag_depth"
                                    | "GL_EXT_shadow_samplers"
                                    | "GL_OES_EGL_image_external"
                            )
                        ) =>
                    {
                        body.push('\n');
                        continue;
                    }
                    _ => {}
                }
            }
        }

        if in_preamble {
            let t = line.trim_start();
            if let Some(directive) = t.strip_prefix('#') {
                match directive.split_whitespace().next() {
                    Some("if" | "ifdef" | "ifndef") => conditional_depth += 1,
                    Some("endif") => conditional_depth = conditional_depth.saturating_sub(1),
                    _ => {}
                }
            } else if !(block_comment || t.is_empty() || t.starts_with("//") || t.starts_with("/*"))
            {
                in_preamble = false;
            }
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < line.len() {
            let rest = &line[i..];
            if block_comment || rest.starts_with("/*") {
                if let Some(end) = rest.find("*/") {
                    body.push_str(&rest[..end + 2]);
                    i += end + 2;
                    block_comment = false;
                    continue;
                }
                body.push_str(rest);
                block_comment = true;
                break;
            }
            if rest.starts_with("//") {
                body.push_str(rest);
                break;
            }
            if !is_ident_char(bytes[i]) {
                let c = rest.chars().next().unwrap();
                body.push(c);
                i += c.len_utf8();
                continue;
            }
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let token = &line[start..i];
            let replacement = match token {
                "attribute" => "in",
                "varying" if vertex => "out",
                "varying" => "in",
                "texture2D" | "textureCube" | "texture3D" | "texture3DOES" | "shadow2DEXT" => {
                    "texture"
                }
                "texture2DProj" | "texture3DProj" | "texture3DProjOES" | "shadow2DProjEXT" => {
                    "textureProj"
                }
                "texture2DLod" | "textureCubeLod" | "texture2DLodEXT" | "textureCubeLodEXT" => {
                    "textureLod"
                }
                "texture2DProjLod" | "texture2DProjLodEXT" => "textureProjLod",
                "texture2DGradEXT" | "textureCubeGradEXT" => "textureGrad",
                "texture2DProjGradEXT" => "textureProjGrad",
                "gl_FragDepthEXT" => "gl_FragDepth",
                "gl_FragColor" if !vertex => {
                    fragment_color = true;
                    body.push_str(&output_name);
                    "[0]"
                }
                "gl_FragData" if !vertex => {
                    fragment_data = true;
                    &output_name
                }
                // Guest preprocessors commonly guard stage precision and
                // version-specific interfaces with these ES built-ins.
                "GL_ES" => "touchHLE_GLSL_ES",
                "__VERSION__" => "touchHLE_ES_VERSION",
                "float16_t" => "float",
                "f16vec2" => "vec2",
                "f16vec3" => "vec3",
                "f16vec4" => "vec4",
                "f16mat2" => "mat2",
                "f16mat3" => "mat3",
                "f16mat4" => "mat4",
                _ => token,
            };
            body.push_str(replacement);
        }
        body.push('\n');
        if in_preamble && conditional_depth == 0 {
            preamble_end = body.len();
        }
    }
    let mut translated = format!(
        "#version 330 core\n#define touchHLE_GLSL_ES 1\n#define touchHLE_ES_VERSION {source_version}\n"
    );
    translated.push_str(&body[..preamble_end]);
    if fragment_color || fragment_data {
        let extent = if fragment_data {
            "gl_MaxDrawBuffers"
        } else {
            "1"
        };
        translated.push_str(&format!(
            "layout(location = 0) out vec4 {output_name}[{extent}];\n"
        ));
    }
    translated.push_str(&body[preamble_end..]);
    translated
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_fragment_shader() {
        let source = "precision mediump float;\nvarying vec2 v_uv;\nvoid main() {\n  gl_FragColor = texture2D(u_tex, v_uv);\n}\n";
        let out = translate_glsl_es_to_330(source, false);
        assert!(out.starts_with("#version 330 core\n"));
        assert!(out.contains("in vec2 v_uv;"));
        assert!(out.contains("texture(u_tex, v_uv)"));
        assert!(out.contains("touchHLE_fragOutput[0]"));
        assert!(!out.contains("gl_FragColor"));
    }

    #[test]
    fn translates_vertex_shader() {
        let source =
            "attribute vec4 a_pos;\nvarying vec2 v_uv;\nvoid main() { gl_Position = a_pos; }\n";
        let out = translate_glsl_es_to_330(source, true);
        assert!(out.contains("in vec4 a_pos;"));
        assert!(out.contains("out vec2 v_uv;"));
        assert!(!out.contains("touchHLE_fragOutput"));
    }
}
