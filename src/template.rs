use color_eyre::{
    eyre::{ContextCompat, Result, WrapErr},
    Help, Report,
};
use execute::{shell, Execute};
use material_colors::theme::Theme;
use owo_colors::{OwoColorize, Stream::Stdout};
use serde_json::json;

use crate::{
    color::color::get_closest_color,
    helpers::{
        apply_opacity_to_schemes, generate_schemes_and_theme, get_syntax, merge_json_source,
    },
    scheme::{SchemeTypes, Schemes},
    ERROR_HL_STYLE, INFO_HL_STYLE, SUCCESS_HL_STYLE, UNDERLINE_STYLE, WARN_HL_STYLE,
};
use matugen_parser::Engine;
use serde::{Deserialize, Serialize};

use std::{collections::HashMap, path::Path, str, sync::Mutex};

use std::{
    fs::{create_dir_all, read_to_string, OpenOptions},
    io::Write,
    path::PathBuf,
};

use directories::BaseDirs;
use rayon::prelude::*;
use resolve_path::PathResolveExt;

use crate::{SchemesEnum, State};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Template {
    pub input_path: PathBuf,
    pub output_path: Option<OutputPath>,
    pub mode: Option<SchemesEnum>,
    pub colors_to_compare: Option<Vec<crate::color::color::ColorDefinition>>,
    pub compare_to: Option<String>,
    pub pre_hook: Option<String>,
    pub post_hook: Option<String>,
    pub input_path_modes: Option<InputPathModes>,
    pub expr_prefix: Option<String>,
    pub expr_postfix: Option<String>,
    pub block_prefix: Option<String>,
    pub block_postfix: Option<String>,
    pub index: Option<i32>,
    pub r#type: Option<SchemeTypes>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(untagged)]
pub enum OutputPath {
    Single(PathBuf),
    Multiple(Vec<PathBuf>),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct InputPathModes {
    pub light: PathBuf,
    pub dark: PathBuf,
}

pub struct TemplateFile<'a> {
    state: &'a State,
    engine: &'a mut Engine,
    scheme_cache: HashMap<SchemeTypes, SchemeCacheEntry>,
}

#[derive(Debug)]
pub struct SchemeCacheEntry {
    pub schemes: Option<Schemes>,
    pub base16: Option<Schemes>,
    pub theme: Option<Theme>,
}

impl TemplateFile<'_> {
    pub fn new<'a>(state: &'a State, engine: &'a mut Engine) -> TemplateFile<'a> {
        TemplateFile {
            state,
            engine,
            scheme_cache: HashMap::new(),
        }
    }

    pub fn generate(&mut self) -> Result<(), Report> {
        info!(
            "Loaded {} templates.",
            &self
                .state
                .config_file
                .templates
                .len()
                .if_supports_color(Stdout, |s| s.style(INFO_HL_STYLE))
        );

        let mut paths_hashmap = HashMap::new();

        for (_i, (name, template)) in self.state.config_file.templates.iter().enumerate() {
            if !template.enabled.unwrap_or(true) {
                debug!("Skipping disabled template: {}", name);
                continue;
            }

            let input_path = if let Some(input_path_mode) = &template.input_path_modes {
                match self.state.default_scheme {
                    SchemesEnum::Light => &input_path_mode.light,
                    SchemesEnum::Dark => &input_path_mode.dark,
                    SchemesEnum::Smart => unreachable!("default_scheme is resolved before storage"),
                }
            } else {
                &template.input_path
            };

            let (input_path_absolute, output_paths_absolute) =
                get_absolute_paths(&self.state.config_path, input_path, &template.output_path)?;

            if !input_path_absolute.exists() {
                warn!(
                    "The {} template in {} doesn't exist, skipping...</>",
                    name.if_supports_color(Stdout, |s| s.style(WARN_HL_STYLE)),
                    input_path_absolute
                        .display()
                        .if_supports_color(Stdout, |s| s.style(UNDERLINE_STYLE))
                );
                continue;
            }

            let old_syntax = match (
                &template.block_prefix,
                &template.block_postfix,
                &template.expr_prefix,
                &template.expr_postfix,
            ) {
                (None, None, None, None) => None,
                _ => {
                    let old_syntax = self.engine.set_syntax(get_syntax(
                        template.block_prefix.as_ref(),
                        template.block_postfix.as_ref(),
                        template.expr_prefix.as_ref(),
                        template.expr_postfix.as_ref(),
                    ));
                    Some(old_syntax)
                }
            };

            let data = read_to_string(&input_path_absolute)
                .wrap_err(format!("Could not read the {} template.", name))
                .suggestion("Try converting the file to use UTF-8 encoding.")?;

            self.engine.add_template(name.to_string(), data);

            paths_hashmap.insert(
                name.to_string(),
                (input_path_absolute.to_path_buf(), output_paths_absolute),
            );

            if let Some(old) = old_syntax {
                self.engine.set_syntax(old);
            };
        }

        let mut templates: Vec<(&String, &Template)> =
            self.state.config_file.templates.iter().collect();
        templates.retain(|(_, template)| template.enabled.unwrap_or(true));
        // Templates with an unspecified `index` default to 0
        templates.sort_by_key(|(_, template)| template.index.unwrap_or(0));

        let templates_length = templates.len();

        for (_, template) in &templates {
            let scheme_type = template.r#type.map(|t| match t {
                SchemeTypes::SchemeSmart => self.state.smart_variant,
                other => other,
            });
            if let Some(scheme_type) = scheme_type {
                if !self.scheme_cache.contains_key(&scheme_type) {
                    let (mut schemes, _, theme, mut base16) = generate_schemes_and_theme(
                        &self.state.args,
                        &self.state.config_file,
                        scheme_type,
                    )?;

                    apply_opacity_to_schemes(&mut base16, self.state.args.opacity);
                    apply_opacity_to_schemes(&mut schemes, self.state.args.opacity);

                    self.scheme_cache.insert(
                        scheme_type,
                        SchemeCacheEntry {
                            schemes,
                            base16,
                            theme,
                        },
                    );
                }
            }
        }

        let parallel_generation = self
            .state
            .config_file
            .config
            .parallel_generation
            .unwrap_or(true);

        let mut groups: Vec<Vec<(usize, &String, &Template)>> = Vec::new();
        for (i, (name, template)) in templates.into_iter().enumerate() {
            let index = template.index.unwrap_or(0);
            let starts_new_group = match groups.last() {
                Some(group) => group
                    .last()
                    .map(|(_, _, t): &(usize, &String, &Template)| t.index.unwrap_or(0) != index)
                    .unwrap_or(true),
                None => true,
            };

            if starts_new_group {
                groups.push(Vec::new());
            }
            groups.last_mut().unwrap().push((i, name, template));
        }

        for group in groups {
            if !parallel_generation || group.len() == 1 {
                for (i, name, template) in group {
                    self.process_template(&paths_hashmap, name, template, templates_length, i)?;
                }
                continue;
            }

            let engines: Vec<Engine> = group.iter().map(|_| self.engine.clone()).collect();

            let results: Vec<Result<(), Report>> = group
                .into_iter()
                .zip(engines)
                .collect::<Vec<_>>()
                .into_par_iter()
                .map(|((i, name, template), mut engine)| {
                    process_template_with_engine(
                        &mut engine,
                        self.state,
                        &self.scheme_cache,
                        &paths_hashmap,
                        name,
                        template,
                        templates_length,
                        i,
                    )
                })
                .collect();

            for result in results {
                result?;
            }
        }

        Ok(())
    }

    fn process_template(
        &mut self,
        paths_hashmap: &HashMap<String, (PathBuf, Vec<PathBuf>)>,
        name: &String,
        template: &Template,
        length: usize,
        index: usize,
    ) -> Result<(), Report> {
        process_template_with_engine(
            &mut *self.engine,
            self.state,
            &self.scheme_cache,
            paths_hashmap,
            name,
            template,
            length,
            index,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn process_template_with_engine(
    engine: &mut Engine,
    state: &State,
    scheme_cache: &HashMap<SchemeTypes, SchemeCacheEntry>,
    paths_hashmap: &HashMap<String, (PathBuf, Vec<PathBuf>)>,
    name: &String,
    template: &Template,
    length: usize,
    index: usize,
) -> Result<(), Report> {
    let scheme_type = template.r#type.map(|t| match t {
        SchemeTypes::SchemeSmart => state.smart_variant,
        other => other,
    });
    if let Some(scheme_type) = scheme_type {
        let entry = scheme_cache
            .get(&scheme_type)
            .wrap_err("Scheme cache entry missing for a referenced scheme type")?;
        change_scheme_type(
            engine,
            &entry.schemes,
            &entry.base16,
            &entry.theme,
            state.default_scheme,
        )?;
    }

    if let Some(hook) = &template.pre_hook {
        info!(
            "Running pre_hook for the {} template.",
            &name.if_supports_color(Stdout, |s| s.style(INFO_HL_STYLE)),
        );
        format_hook(
            engine,
            hook,
            &template.colors_to_compare,
            &template.compare_to,
        )
        .wrap_err(format!("Failed to format the following hook:\n{}", hook))?;
    }

    if template.output_path.is_some() {
        let (input_path_absolute, output_paths_absolute) = paths_hashmap
            .get(name)
            .wrap_err("Failed to get the input and output paths from hashmap")?;

        for output_path_absolute in output_paths_absolute {
            debug!(
                "Trying to write the {} template from {} to {}",
                name,
                input_path_absolute.display(),
                output_path_absolute.display()
            );

            render_and_write_template(engine, state, name, output_path_absolute, length, index)?;
        }
    }

    if let Some(hook) = &template.post_hook {
        info!(
            "Running post_hook for the {} template.",
            &name.if_supports_color(Stdout, |s| s.style(INFO_HL_STYLE)),
        );
        format_hook(
            engine,
            hook,
            &template.colors_to_compare,
            &template.compare_to,
        )
        .wrap_err(format!("Failed to format the following hook:\n{}", hook))?;
    }

    if template.r#type.is_some() {
        change_scheme_type(
            engine,
            &state.schemes,
            &state.base16,
            &state.theme,
            state.default_scheme,
        )?;
    }

    Ok(())
}

static ERROR_PRINT_LOCK: Mutex<()> = Mutex::new(());

fn render_and_write_template(
    engine: &Engine,
    state: &State,
    name: &str,
    output_path_absolute: &PathBuf,
    length: usize,
    index: usize,
) -> Result<(), Report> {
    let data = match engine.render(name) {
        Ok(v) => v,
        Err(errors) => {
            {
                let _guard = ERROR_PRINT_LOCK.lock().unwrap();
                for err in errors {
                    err.emit(engine)?;
                }
            }

            if state.args.continue_on_error.unwrap_or(false) {
                return Ok(());
            }

            return Err(Report::msg(format!(
                "Failed to render the {} template",
                name
            )));
        }
    };

    let out = if state.args.prefix.is_some() && !cfg!(windows) {
        let mut prefix_path = PathBuf::from(
            state
                .args
                .prefix
                .as_ref()
                .ok_or_else(|| Report::msg("Couldn't get the prefix path"))?,
        );

        let output_path = match output_path_absolute.strip_prefix("/") {
            Ok(v) => v,
            Err(e) => {
                return Err(Report::msg(format!(
                    "Output path is not an absolute path: {}",
                    e
                )))
            }
        };

        prefix_path.push(output_path);

        prefix_path
    } else {
        output_path_absolute.to_path_buf()
    };

    create_missing_folders(&out).wrap_err(format!(
        "Failed to create the missing folders for {}",
        &out.display()
    ))?;

    debug!("out: {:?}", out);

    if out.exists() {
        let meta = std::fs::metadata(&out).wrap_err(format!(
            "Failed to get file metadata for {}",
            &out.display()
        ))?;

        if meta.permissions().readonly() {
            error!(
                "The {} file is {}, not writing to it.",
                output_path_absolute
                    .display()
                    .if_supports_color(Stdout, |s| s.style(ERROR_HL_STYLE)),
                "Read-only".if_supports_color(Stdout, |s| s.style(ERROR_HL_STYLE)),
            );
            return Ok(());
        }
    }

    let mut output_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(out)?;

    output_file.write_all(data.as_bytes())?;

    success!(
        "[{}/{}] Exported the {} template to {}",
        index + 1,
        length,
        name.if_supports_color(Stdout, |s| s.style(SUCCESS_HL_STYLE)),
        output_path_absolute
            .display()
            .if_supports_color(Stdout, |s| s.style(UNDERLINE_STYLE)),
    );

    Ok(())
}

fn change_scheme_type(
    engine: &mut Engine,
    md3_schemes: &Option<Schemes>,
    base16_schemes: &Option<Schemes>,
    theme: &Option<Theme>,
    default_scheme: SchemesEnum,
) -> Result<(), Report> {
    engine.remove_key_from_context("colors");
    engine.remove_key_from_context("base16");
    engine.remove_key_from_context("palettes");

    let json = merge_json_source(
        serde_json::json!({}),
        md3_schemes,
        base16_schemes,
        theme,
        default_scheme,
    )?;

    engine.add_context(json);

    Ok(())
}

pub fn format_hook(
    engine: &mut Engine,
    hook: &String,
    colors_to_compare: &Option<Vec<crate::color::color::ColorDefinition>>,
    compare_to: &Option<String>,
) -> Result<(), Report> {
    if let (Some(compare), Some(to)) = (colors_to_compare, compare_to) {
        let res = match engine.compile(to.to_string()) {
            Ok(v) => v,
            Err(errors) => {
                let _guard = ERROR_PRINT_LOCK.lock().unwrap();
                eprintln!("Error when formatting hook:\n{}", &hook);
                for err in errors {
                    err.emit(&engine)?;
                }
                return Err(color_eyre::eyre::eyre!(
                    "Failed to compile compare_to template"
                ));
            }
        };
        let closest_color = get_closest_color(compare, &res)?;
        engine.add_context(json!({
            "closest_color": closest_color
        }));
    }

    let res = match engine.compile((&hook).to_string()) {
        Ok(v) => v,
        Err(errors) => {
            let _guard = ERROR_PRINT_LOCK.lock().unwrap();
            eprintln!("Error when formatting hook:\n{}", &hook);
            for err in errors {
                err.emit(&engine)?;
            }
            return Err(color_eyre::eyre::eyre!("Failed to compile hook template"));
        }
    };

    let res = expand_tilde(&res);
    let mut command = shell(&res);

    // FIXME: figure out why this doesnt work even though its in the docs
    // command.stdout(Stdio::piped());
    // command.stderr(Stdio::piped());

    let output = command.execute_output()?;

    if let Some(exit_code) = output.status.code() {
        if exit_code != 0 {
            error!("Failed executing command: {:?}", &res)
        }
    } else {
        eprintln!("Interrupted!");
    }

    if !&output.stdout.is_empty() {
        success!(
            "{}:\n{}",
            "Stdout".if_supports_color(Stdout, |s| s.style(SUCCESS_HL_STYLE)),
            String::from_utf8(output.stdout).unwrap()
        );
    }
    if !&output.stderr.is_empty() {
        error!(
            "{}:\n{}",
            "Stderr".if_supports_color(Stdout, |s| s.style(ERROR_HL_STYLE)),
            String::from_utf8(output.stderr).unwrap()
        );
    }

    Ok(())
}

fn expand_tilde(input: &str) -> String {
    let Some(base_dirs) = BaseDirs::new() else {
        return input.to_string();
    };
    let home = base_dirs.home_dir().to_string_lossy().to_string();
    input
        .replace("~/", &format!("{}{}", home, std::path::MAIN_SEPARATOR))
        .replace(
            &format!("~{}", std::path::MAIN_SEPARATOR),
            &format!("{}{}", home, std::path::MAIN_SEPARATOR),
        )
}

#[allow(clippy::manual_strip)]
pub trait StripCanonicalization
where
    Self: AsRef<Path>,
{
    #[cfg(not(target_os = "windows"))]
    fn strip_canonicalization(&self) -> PathBuf {
        self.as_ref().to_path_buf()
    }

    #[cfg(target_os = "windows")]
    fn strip_canonicalization(&self) -> PathBuf {
        const VERBATIM_PREFIX: &str = r#"\\?\"#;
        let p = self.as_ref().display().to_string();
        if p.starts_with(VERBATIM_PREFIX) {
            PathBuf::from(&p[VERBATIM_PREFIX.len()..])
        } else {
            self.as_ref().to_path_buf()
        }
    }
}

impl StripCanonicalization for PathBuf {}

fn create_missing_folders(output_path_absolute: &Path) -> Result<(), Report> {
    let parent_folder = &output_path_absolute
        .parent()
        .wrap_err("Could not get the parent of the output path.")?;
    if !parent_folder.exists() {
        error!(
            "The {} folder doesnt exist, trying to create...",
            &parent_folder
                .display()
                .if_supports_color(Stdout, |s| s.style(WARN_HL_STYLE)),
        );
        debug!("{}", parent_folder.display());
        create_dir_all(parent_folder)?;
    };
    Ok(())
}

pub fn get_absolute_path(base_path: &PathBuf, relative_path: &PathBuf) -> Result<PathBuf, Report> {
    let base = std::fs::canonicalize(base_path)?;
    let absolute = relative_path
        .try_resolve_in(&base)?
        .to_path_buf()
        .strip_canonicalization();
    Ok(absolute)
}

fn get_absolute_paths(
    config_path: &Option<PathBuf>,
    input_path: &PathBuf,
    output_paths: &Option<OutputPath>,
) -> Result<(PathBuf, Vec<PathBuf>), Report> {
    let output_paths = match output_paths {
        Some(OutputPath::Single(path)) => &Vec::from([path.to_path_buf()]),
        Some(OutputPath::Multiple(paths)) => paths,
        None => &Vec::new(),
    };

    let (input_path_absolute, output_paths_absolute) = if let Some(p) = config_path {
        let base = std::fs::canonicalize(p)?;
        let mut paths = Vec::new();

        for output_path in output_paths {
            paths.push(
                output_path
                    .try_resolve_in(&base)?
                    .to_path_buf()
                    .strip_canonicalization(),
            );
        }

        (
            input_path
                .try_resolve_in(&base)?
                .to_path_buf()
                .strip_canonicalization(),
            paths,
        )
    } else {
        let mut paths = Vec::new();

        for output_path in output_paths {
            paths.push(output_path.try_resolve()?.to_path_buf());
        }

        (input_path.try_resolve()?.to_path_buf(), paths)
    };
    Ok((input_path_absolute, output_paths_absolute))
}
