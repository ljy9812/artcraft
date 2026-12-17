//! The app: owns the backend, the pages and the overlays; routes backend events to whoever is
//! waiting for them and page requests to the services that fulfil them.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use crate::{Branding, FileDialogAnswer, FileDialogKind, FileDialogRequest, Services, eframe};

use egui::{Id, Ui};
use serde::{Deserialize, Serialize};

use crate::backend::audio::AudioPlayer;
use crate::backend::media_cache::MediaCache;
use crate::backend::wire::{Prompt, SessionUser};
use crate::backend::providers::Provider;
use crate::backend::{Backend, Event, Modality, SHARE_URL_BASE};
use crate::feed::grid::{RatioCache, ViewMode};
use crate::feed::store::{FeedNotice, FeedStore};
use crate::feed::types::{FeedItem, MediaKind};
use crate::models::Catalog;
use crate::backend::wire::{Character, JobPhase};
use crate::overlays::account::{LoginAction, LoginDialog, SettingsAction, settings_dialog};
use crate::overlays::characters::{CharactersAction, CharactersModal};
use crate::overlays::library_picker::{LibraryPicker, PickerAction};
use crate::overlays::lightbox::{Lightbox, LightboxAction, fit_inside};
use crate::overlays::providers::{AccountAction, AccountsView, SetupAction, setup_dialog};
#[cfg(not(target_env = "ohos"))]
use crate::overlays::providers::{LoginEvent, MidjourneyLogin};
use crate::pages::common::{self, AppRequest, Env, FeedKey, FilePickTarget};
use crate::pages::create_audio::{AudioSettings, CreateAudioPage};
use crate::pages::create_image::{CreateImagePage, ImageSettings};
use crate::pages::create_video::{CreateVideoPage, VideoSettings};
use crate::pages::other;
use crate::prompt_box::refs::{ImageSlot, RefKind, RefMedia, References};
use crate::services;
use crate::shell::{self, Account, CompactChrome, FeedToggles, Page, ShellAction};
use crate::theme;
use crate::ui::toast::Toasts;
use crate::ui::{widgets, window};

/// Builds the page environment from the app's fields (disjoint borrows, so pages can be
/// borrowed mutably alongside it).
macro_rules! env {
  ($app:ident, $ctx:expr) => {
    Env { ctx: $ctx.clone(), backend: &$app.backend, cache: &mut $app.cache, audio: &mut $app.player, toasts: &mut $app.toasts, catalog: &$app.catalog, signed_in: $app.user.is_some(), enter_to_generate: $app.enter_to_generate, view_mode: $app.view_mode, autoplay: $app.autoplay, ratios: &mut $app.ratios, prompts: &$app.prompts, requests: &mut $app.requests, characters: &$app.characters, has_file_dialog: $app.services.file_dialog.is_some() }
  };
}

const STORAGE_KEY: &str = "artcraft-native";
const JOB_POLL_INTERVAL: f64 = 5.0;
const CREDITS_INTERVAL: f64 = 60.0;
const MODEL_RETRY_INTERVAL: f64 = 15.0;
/// List view: prompt records fetched per frame at most.
const PROMPT_FETCHES_PER_FRAME: usize = 8;
/// Every create page's model listing.
const MODALITIES: [Modality; 3] = [Modality::Image, Modality::Video, Modality::Audio];

/// Preferences that survive restarts.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
  page: Page,
  enter_to_generate: bool,
  view_mode: ViewMode,
  autoplay: bool,
  sidebar_open: bool,
  image: ImageSettings,
  video: VideoSettings,
  audio: AudioSettings,
}

impl Default for Saved {
  fn default() -> Self {
    Self { page: Page::CreateImage, enter_to_generate: false, view_mode: ViewMode::Grid, autoplay: true, sidebar_open: true, image: ImageSettings { count: 1, ..Default::default() }, video: VideoSettings::default(), audio: AudioSettings::default() }
  }
}

enum PendingDialogTarget {
  PickFiles(FilePickTarget),
  CharacterReference,
  DownloadSingle { url: String },
  DownloadFolder { items: Vec<(String, String)> },
}

struct PendingFileDialog {
  rx: mpsc::Receiver<FileDialogAnswer>,
  target: PendingDialogTarget,
}

pub struct ArtcraftApp {
  ctx: egui::Context,
  branding: Branding,
  /// Optional platform services supplied by the embedding host (file picker, URL opener).
  pub services: Services,
  brand_icon: egui::TextureHandle,
  backend: Backend,
  cache: MediaCache,
  player: AudioPlayer,
  toasts: Toasts,
  catalog: Catalog,
  user: Option<SessionUser>,
  credits: Option<u64>,
  page: Page,
  enter_to_generate: bool,
  view_mode: ViewMode,
  autoplay: bool,
  sidebar_open: bool,
  image: CreateImagePage,
  video: CreateVideoPage,
  audio: CreateAudioPage,
  library: FeedStore,
  ratios: RatioCache,
  /// Prompt texts by prompt token (list view, lightbox).
  prompts: HashMap<String, String>,
  prompt_records: HashMap<String, Prompt>,
  requested_prompts: HashSet<String>,
  /// A Recreate waiting for its prompt record.
  pending_recreate: Option<(MediaKind, String)>,
  /// Which feed a batch expansion belongs to.
  batch_kinds: HashMap<String, MediaKind>,
  lightbox: Option<Lightbox>,
  picker: Option<LibraryPicker>,
  login: Option<LoginDialog>,
  characters_modal: Option<CharactersModal>,
  characters: Vec<Character>,
  /// Characters being made: (job token, name).
  pending_characters: Vec<(String, String)>,
  settings_open: bool,
  /// "Set up {provider}", after generating needed an account that isn't connected.
  provider_setup: Option<Provider>,
  #[cfg(not(target_env = "ohos"))]
  midjourney_login: Option<MidjourneyLogin>,
  /// The fal key being typed (setup dialog and Settings).
  fal_key_input: String,
  preview: Option<String>,
  requests: Vec<AppRequest>,
  pending_dialogs: Vec<PendingFileDialog>,
  screenshot: Option<ScreenshotRequest>,
  next_poll: f64,
  next_credits: f64,
  models_retry_at: Option<f64>,
  /// A saved choice changed this frame; write it before the next frame.
  persist_now: bool,
}

impl ArtcraftApp {
  /// Creates the standalone upstream application with its usual data directory.
  #[cfg(feature = "upstream-branding")]
  pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
    Self::with_branding(cc, Branding::UPSTREAM, crate::backend::session::data_root())
  }

  /// Creates an embedded application. `data_root` holds sessions, settings and provider jobs.
  /// The host owns egui preference storage (`cc.storage`) and the native window's title/icon.
  pub fn with_branding(cc: &eframe::CreationContext<'_>, branding: Branding, data_root: impl Into<PathBuf>) -> Self {
    theme::apply(&cc.egui_ctx);
    egui_extras::install_image_loaders(&cc.egui_ctx);
    let mut saved: Saved = cc.storage.and_then(|s| eframe::get_value(s, STORAGE_KEY)).unwrap_or_default();
    if let Some(page) = std::env::var("ARTCRAFT_PAGE").ok().and_then(|p| Page::from_slug(&p)) {
      saved.page = page;
    }
    let brand_image = image::load_from_memory(branding.icon_png)
      .ok()
      .map(|image| {
        let rgba = image.into_rgba8();
        egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw())
      })
      .unwrap_or_else(|| egui::ColorImage::filled([1, 1], egui::Color32::TRANSPARENT));
    let brand_icon = cc.egui_ctx.load_texture("app-branding", brand_image, egui::TextureOptions::LINEAR);
    let backend = Backend::new(cc.egui_ctx.clone(), data_root.into());
    let cache = MediaCache::new(backend.runtime(), backend.http());
    let player = AudioPlayer::new(backend.runtime(), backend.http());
    for modality in MODALITIES {
      backend.load_models(modality);
    }
    backend.refresh_session();
    let mut app = Self {
      ctx: cc.egui_ctx.clone(),
      branding,
      services: Services::default(),
      brand_icon,
      cache,
      player,
      toasts: Toasts::default(),
      catalog: Catalog::default(),
      user: None,
      credits: None,
      page: saved.page,
      enter_to_generate: saved.enter_to_generate,
      view_mode: saved.view_mode,
      autoplay: saved.autoplay,
      sidebar_open: saved.sidebar_open,
      image: CreateImagePage::new(saved.image),
      video: CreateVideoPage::new(saved.video),
      audio: CreateAudioPage::new(saved.audio),
      library: FeedStore::default(),
      ratios: RatioCache::default(),
      prompts: HashMap::new(),
      prompt_records: HashMap::new(),
      requested_prompts: HashSet::new(),
      pending_recreate: None,
      batch_kinds: HashMap::new(),
      lightbox: None,
      picker: None,
      login: None,
      characters_modal: None,
      characters: Vec::new(),
      pending_characters: Vec::new(),
      settings_open: false,
      provider_setup: None,
      #[cfg(not(target_env = "ohos"))]
      midjourney_login: None,
      fal_key_input: String::new(),
      preview: None,
      requests: Vec::new(),
      pending_dialogs: Vec::new(),
      screenshot: ScreenshotRequest::from_env(),
      next_poll: 0.0,
      next_credits: CREDITS_INTERVAL,
      models_retry_at: None,
      persist_now: false,
      backend,
    };
    app.restore_provider_jobs();
    // Diagnostics: `ARTCRAFT_OPEN=settings` or `midjourney-login` opens that dialog at launch.
    match std::env::var("ARTCRAFT_OPEN").as_deref() {
      Ok("settings") => app.settings_open = true,
      Ok("midjourney-login") => app.account_action(AccountAction::ConnectMidjourney),
      _ => {},
    }
    app
  }

  /// Attaches host platform services (non-blocking file picker and URL opener).
  pub fn with_services(mut self, services: Services) -> Self {
    services::sync_open_url(&self.ctx, services.open_url.clone());
    self.services = services;
    self
  }

  /// Runs one frame inside an active egui pass. The host handles platform output and storage.
  /// Desktop Midjourney login requires the `eframe::App` path for its native window handle.
  pub fn show(&mut self, ctx: &egui::Context) {
    #[cfg(not(target_env = "ohos"))]
    if self.midjourney_login.take().is_some() {
      self.toasts.error("Midjourney sign-in requires the eframe host window.");
    }
    self.tick(ctx);
    let mut ui = Ui::new(ctx.clone(), Id::new("artcraft-root"), egui::UiBuilder::new().max_rect(ctx.content_rect()));
    self.draw(&mut ui, None);
  }

  /// Pending cards for the Midjourney and fal jobs still running.
  fn restore_provider_jobs(&mut self) {
    self.image.feed.restore_local(&self.backend.provider_jobs(), &self.catalog);
  }

  // --- Events from the backend -------------------------------------------------------------

  fn handle_event(&mut self, ctx: &egui::Context, event: Event) {
    match event {
      Event::Session(user) => {
        let changed = self.user.as_ref().map(|u| &u.username) != user.as_ref().map(|u| &u.username);
        self.user = user;
        if changed {
          for feed in self.feeds_mut() {
            feed.reset();
          }
          self.restore_provider_jobs();
          self.next_poll = 0.0;
        }
        if self.user.is_some() {
          self.login = None;
          if changed {
            self.backend.load_characters();
          }
        } else {
          self.credits = None;
          if let Some(login) = &mut self.login {
            login.busy = false;
          }
        }
      },
      Event::LoginFailed(message) => {
        if let Some(login) = &mut self.login {
          login.busy = false;
          login.device = None;
          login.error = Some(message);
        }
      },
      Event::DeviceLogin { url, code } => {
        if let Some(login) = &mut self.login {
          login.device = Some((url, code));
        }
      },
      Event::Credits(credits) => self.credits = Some(credits),
      Event::Models(modality, Ok(models)) => match modality {
        Modality::Image => self.catalog.set_image(models),
        Modality::Video => self.catalog.set_video(models),
        Modality::Audio => self.catalog.set_audio(models),
      },
      Event::Models(_, Err(message)) => {
        if self.models_retry_at.is_none() {
          self.toasts.error(format!("Couldn't load models: {message}"));
        }
        self.models_retry_at = Some(ctx.input(|i| i.time) + MODEL_RETRY_INTERVAL);
      },
      Event::Cost { key, credits } => {
        for cost in [&mut self.image.cost, &mut self.video.cost, &mut self.audio.cost] {
          cost.apply(&key, credits);
        }
      },
      Event::Enqueued { modality, job_tokens, meta } => {
        let mut env = env!(self, ctx);
        match modality {
          Modality::Image => self.image.on_enqueued(&mut env, &job_tokens, &meta),
          Modality::Video => self.video.on_enqueued(&mut env, &job_tokens, &meta),
          Modality::Audio => self.audio.on_enqueued(&mut env, &job_tokens, &meta),
        }
        self.next_poll = ctx.input(|i| i.time) + 2.0;
      },
      Event::EnqueueFailed { modality, message, status } => {
        let mut env = env!(self, ctx);
        match modality {
          Modality::Image => self.image.on_enqueue_failed(&mut env, &message),
          Modality::Video => self.video.on_enqueue_failed(&mut env, &message),
          Modality::Audio => self.audio.on_enqueue_failed(&mut env, &message, status),
        }
      },
      Event::Uploaded { ref_id, result } => {
        if let Some(modal) = &mut self.characters_modal {
          match modal.apply_upload(ref_id, result.clone()) {
            Some(Err(err)) => {
              self.toasts.error(format!("Failed to upload the reference image: {err}"));
              return;
            },
            Some(Ok(())) => return,
            None => {},
          }
        }
        if self.image.refs.find_mut(ref_id).is_some() {
          common::apply_upload(&mut self.toasts, &mut self.image.refs, ref_id, result);
        } else if self.audio.refs.find_mut(ref_id).is_some() {
          if common::apply_upload(&mut self.toasts, &mut self.audio.refs, ref_id, result) {
            self.audio.check_durations(&mut self.toasts, ref_id);
          }
        } else if common::apply_upload(&mut self.toasts, &mut self.video.refs, ref_id, result) {
          let mut env = env!(self, ctx);
          self.video.check_durations(&mut env, ref_id);
        }
      },
      Event::Jobs(jobs) => {
        // Characters being made finish as jobs too.
        let before = self.pending_characters.len();
        let toasts = &mut self.toasts;
        self.pending_characters.retain(|(job, name)| match jobs.iter().find(|j| &j.job_token == job).map(|j| j.status.phase()) {
          Some(JobPhase::Succeeded) => false,
          Some(JobPhase::Failed) => {
            toasts.error(format!("Character \u{201c}{name}\u{201d} failed to create"));
            false
          },
          _ => true,
        });
        if self.pending_characters.len() != before {
          self.backend.load_characters();
        }
        for (kind, notices) in [(MediaKind::Image, self.image.feed.apply_jobs(MediaKind::Image, &jobs, &self.catalog)), (MediaKind::Video, self.video.feed.apply_jobs(MediaKind::Video, &jobs, &self.catalog)), (MediaKind::Audio, self.audio.feed.apply_jobs(MediaKind::Audio, &jobs, &self.catalog))] {
          for notice in notices {
            match notice {
              FeedNotice::Completed => {
                self.toasts.success(format!("{} generation complete!", kind.label()));
                self.backend.refresh_credits();
              },
              FeedNotice::Failed(reason) => self.toasts.error(reason),
              FeedNotice::LoadBatch { job_token, batch_token } => {
                self.batch_kinds.insert(job_token.clone(), kind);
                self.backend.load_batch(job_token, batch_token);
              },
            }
          }
        }
      },
      // The picker's pages come back under its own name.
      Event::LibraryPage { key, page, items, total_pages } => match FeedKey::from_name(&key) {
        Some(feed) => self.feed_mut(feed).apply_library_page(feed.kind(), page, &items, total_pages),
        None => {
          if let Some(p) = &mut self.picker {
            p.apply_page(page, items, total_pages);
          }
        },
      },
      Event::LibraryFailed { key, message } => {
        match FeedKey::from_name(&key) {
          Some(feed) => self.feed_mut(feed).library_failed(),
          None => {
            if let Some(p) = &mut self.picker {
              p.loading = false;
              p.has_more = false;
            }
          },
        }
        self.toasts.error(format!("Couldn't load your library: {message}"));
      },
      Event::Batch { job_token, items } => {
        let kind = self.batch_kinds.remove(&job_token).unwrap_or(MediaKind::Image);
        self.feed_mut(FeedKey::of(kind)).apply_batch(kind, &items);
      },
      Event::Prompt(prompt) => {
        if let Some(text) = &prompt.maybe_positive_prompt {
          self.prompts.insert(prompt.token.clone(), text.clone());
        }
        if self.pending_recreate.as_ref().is_some_and(|(_, t)| *t == prompt.token) {
          if let Some((kind, _)) = self.pending_recreate.take() {
            self.apply_recreate(kind, &prompt);
          }
        }
        self.prompt_records.insert(prompt.token.clone(), prompt);
      },
      Event::Characters(list) => self.characters = list,
      Event::CharacterCreating { job_token, name } => {
        self.toasts.success(format!("Character \u{201c}{name}\u{201d} is being created"));
        self.pending_characters.push((job_token, name));
        self.next_poll = 0.0;
      },
      Event::CharacterChanged => self.backend.load_characters(),
      Event::ProviderSetupNeeded(provider) => {
        self.image.generating = false;
        self.provider_setup = Some(provider);
      },
      Event::ProviderJobFinished { job_id, batch_token } => {
        if self.image.feed.finish_local(&job_id) {
          self.toasts.success("Image generation complete!");
        }
        // The batch brings the images into the feed.
        self.batch_kinds.insert(job_id.clone(), MediaKind::Image);
        self.backend.load_batch(job_id, batch_token);
      },
      Event::ProviderJobFailed { job_id, reason } => {
        self.image.feed.fail_local(&job_id, &reason);
        self.toasts.error(reason);
      },
      Event::ProviderAccountsChanged => {},
      Event::Deleted(token) => {
        for feed in self.feeds_mut() {
          feed.remove_item(&token);
        }
        if self.lightbox.as_ref().is_some_and(|l| l.token == token) {
          self.lightbox = None;
        }
      },
      Event::Saved(path) => self.toasts.success(format!("Downloaded {}", common::file_name(&path))),
      Event::Toast { error, message } => {
        if error {
          self.toasts.error(message);
        } else {
          self.toasts.success(message);
        }
      },
    }
  }

  // --- Requests from the pages -------------------------------------------------------------

  fn handle_request(&mut self, ctx: &egui::Context, request: AppRequest) {
    match request {
      AppRequest::SignIn => self.open_login(),
      AppRequest::Open { kind, token } => {
        if let Some(item) = self.find_item(&token) {
          self.request_prompt(item.prompt_token.clone());
        }
        self.lightbox = Some(Lightbox::new(kind, token));
      },
      AppRequest::PickFromLibrary { kind, slot, max, page } => {
        let Some(user) = &self.user else {
          self.open_login();
          return;
        };
        let refs = self.refs(page);
        let attached: HashSet<String> = refs.list(kind).iter().chain(refs.first_frame.iter()).chain(refs.last_frame.iter()).filter_map(|r| r.token.clone()).collect();
        let mut picker = LibraryPicker::new(kind, slot, page, max, attached);
        picker.loading = true;
        self.backend.load_library("picker".to_owned(), user.username.clone(), picker.media_class(), 0);
        self.picker = Some(picker);
      },
      AppRequest::PickFiles { kinds, multiple, target } => {
        let req = FileDialogRequest { kind: if multiple { FileDialogKind::OpenMany } else { FileDialogKind::Open }, title: None, filters: common::file_dialog_filters(&kinds), directory: None, file_name: None };
        self.start_file_dialog(req, PendingDialogTarget::PickFiles(target));
      },
      AppRequest::MakeVideo { token } => {
        let Some(item) = self.find_item(&token) else {
          return;
        };
        let image = RefMedia::from_library(RefKind::Image, item.token.clone(), item.thumbnail.clone(), Some(item.full_url.clone()), 0.0);
        self.video.set_start_image(image);
        self.navigate(Page::CreateVideo);
      },
      AppRequest::Recreate { kind, token } => {
        let Some(prompt_token) = self.find_item(&token).and_then(|i| i.prompt_token.clone()) else {
          self.toasts.error("Could not load the original prompt.");
          return;
        };
        match self.prompt_records.get(&prompt_token).cloned() {
          Some(prompt) => self.apply_recreate(kind, &prompt),
          None => {
            self.pending_recreate = Some((kind, prompt_token.clone()));
            self.requested_prompts.insert(prompt_token.clone());
            self.backend.load_prompt(prompt_token);
          },
        }
      },
      AppRequest::Share(token) => {
        ctx.copy_text(format!("{SHARE_URL_BASE}{token}"));
        self.toasts.success("Share link copied");
      },
      AppRequest::CopyText(text) => {
        ctx.copy_text(text);
        self.toasts.success("Prompt copied");
      },
      AppRequest::Download(tokens) => self.download(&tokens),
      AppRequest::Preview(url) => self.preview = Some(url),
      AppRequest::ToggleAudio { ref_id, url } => self.player.toggle(ctx, &format!("ref:{ref_id}"), &url),
      AppRequest::OpenCharacters => {
        if self.user.is_none() {
          self.open_login();
          return;
        }
        self.backend.load_characters();
        self.characters_modal = Some(CharactersModal::new());
      },
      AppRequest::PlayExternally(url) => {
        if self.services.open_url.is_some() || cfg!(target_env = "ohos") {
          if let Err(err) = services::open_url(ctx, &url) {
            self.toasts.error(format!("Couldn't open the file: {err}"));
          }
        } else {
          #[cfg(not(target_env = "ohos"))]
          if let Err(err) = open::that(&url) {
            self.toasts.error(format!("Couldn't open the file: {err}"));
          }
        }
      },
      AppRequest::LoadMoreLibrary(key) => {
        let Some(user) = &self.user else {
          return;
        };
        let username = user.username.clone();
        if let Some(page) = self.feed_mut(key).next_library_page() {
          self.backend.load_library(key.name().to_owned(), username, key.media_classes(), page);
        }
      },
    }
  }

  fn apply_recreate(&mut self, kind: MediaKind, prompt: &Prompt) {
    match kind {
      MediaKind::Image => {
        self.image.apply_prompt(prompt);
        self.navigate(Page::CreateImage);
      },
      MediaKind::Video => {
        self.video.apply_prompt(prompt);
        self.navigate(Page::CreateVideo);
      },
      // Audio isn't recreated yet (no Recreate button offers it).
      MediaKind::Audio => {},
    }
  }

  fn start_file_dialog(&mut self, request: FileDialogRequest, target: PendingDialogTarget) {
    let Some(handler) = &self.services.file_dialog else {
      self.toasts.error("File picking requires a native file picker from the host.");
      return;
    };
    let rx = handler(request);
    self.pending_dialogs.push(PendingFileDialog { rx, target });
  }

  fn poll_file_dialogs(&mut self, ctx: &egui::Context) {
    let mut ready = Vec::new();
    let mut i = 0;
    while i < self.pending_dialogs.len() {
      match self.pending_dialogs[i].rx.try_recv() {
        Ok(answer) => {
          let pending = self.pending_dialogs.swap_remove(i);
          ready.push((pending.target, answer));
        },
        Err(mpsc::TryRecvError::Disconnected) => {
          self.pending_dialogs.swap_remove(i);
        },
        Err(mpsc::TryRecvError::Empty) => {
          i += 1;
        },
      }
    }
    for (target, answer) in ready {
      self.apply_file_dialog_answer(ctx, target, answer);
    }
  }

  fn apply_file_dialog_answer(&mut self, ctx: &egui::Context, target: PendingDialogTarget, answer: FileDialogAnswer) {
    let paths = match answer {
      Ok(paths) => paths,
      Err(err) => {
        self.toasts.error(format!("File dialog failed: {err}"));
        return;
      },
    };
    if paths.is_empty() {
      return;
    }
    match target {
      PendingDialogTarget::PickFiles(FilePickTarget::ImageRefs { max_images }) => {
        let free = max_images.saturating_sub(self.image.refs.images.len());
        let mut env = env!(self, ctx);
        for path in paths.into_iter().take(free) {
          common::upload_path(&mut env, &mut self.image.refs, &path, RefKind::Image, ImageSlot::Reference);
        }
      },
      PendingDialogTarget::PickFiles(FilePickTarget::VideoRefs { slot }) => {
        let mut env = env!(self, ctx);
        self.video.add_picked_files(&mut env, &paths, slot);
      },
      PendingDialogTarget::PickFiles(FilePickTarget::AudioRefs) => {
        let mut env = env!(self, ctx);
        self.audio.add_picked_audio(&mut env, &paths);
      },
      PendingDialogTarget::PickFiles(FilePickTarget::AudioImageRef) => {
        if let Some(path) = paths.first() {
          let mut env = env!(self, ctx);
          self.audio.add_picked_image(&mut env, path);
        }
      },
      PendingDialogTarget::CharacterReference => {
        if let (Some(modal), Some(path)) = (&mut self.characters_modal, paths.into_iter().next()) {
          match modal.attach_picked_reference(ctx, &mut self.cache, path) {
            CharactersAction::Upload { ref_id, path } => self.backend.upload_file(ref_id, RefKind::Image, path),
            CharactersAction::Toast(message) => self.toasts.error(message),
            _ => {},
          }
        }
      },
      PendingDialogTarget::DownloadSingle { url } => {
        if let Some(path) = paths.into_iter().next() {
          self.backend.save_url(url, path);
        }
      },
      PendingDialogTarget::DownloadFolder { items } => {
        if let Some(dir) = paths.into_iter().next() {
          for (url, name) in items {
            self.backend.save_url(url, dir.join(name));
          }
          for feed in self.feeds_mut() {
            feed.selecting = false;
            feed.selected.clear();
          }
        }
      },
    }
  }

  fn download(&mut self, tokens: &[String]) {
    let items: Vec<FeedItem> = tokens.iter().filter_map(|t| self.find_item(t).cloned()).collect();
    if items.is_empty() {
      return;
    }
    if self.services.file_dialog.is_some() {
      match items.as_slice() {
        [item] => {
          let req = FileDialogRequest { kind: FileDialogKind::Save, title: Some("Save media".to_owned()), filters: Vec::new(), directory: None, file_name: Some(file_name_for(item)) };
          self.start_file_dialog(req, PendingDialogTarget::DownloadSingle { url: item.full_url.clone() });
        },
        many => {
          let req = FileDialogRequest { kind: FileDialogKind::Folder, title: Some("Choose download folder".to_owned()), filters: Vec::new(), directory: None, file_name: None };
          let entries = many.iter().map(|item| (item.full_url.clone(), file_name_for(item))).collect();
          self.start_file_dialog(req, PendingDialogTarget::DownloadFolder { items: entries });
        },
      }
      return;
    }
    #[cfg(all(not(target_env = "ohos"), feature = "upstream-branding"))]
    match items.as_slice() {
      [item] => {
        let name = file_name_for(item);
        if let Some(path) = rfd::FileDialog::new().set_file_name(&name).save_file() {
          self.backend.save_url(item.full_url.clone(), path);
        }
      },
      many => {
        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
          for item in many {
            self.backend.save_url(item.full_url.clone(), dir.join(file_name_for(item)));
          }
          for feed in self.feeds_mut() {
            feed.selecting = false;
            feed.selected.clear();
          }
        }
      },
    }
    #[cfg(any(target_env = "ohos", not(feature = "upstream-branding")))]
    {
      let _ = items;
      self.toasts.error("Saving files requires a native file picker from the host.");
    }
  }

  fn find_item(&self, token: &str) -> Option<&FeedItem> {
    self.feeds().into_iter().find_map(|f| f.find(token))
  }

  fn feeds(&self) -> [&FeedStore; 4] {
    [&self.image.feed, &self.video.feed, &self.audio.feed, &self.library]
  }

  fn feeds_mut(&mut self) -> [&mut FeedStore; 4] {
    [&mut self.image.feed, &mut self.video.feed, &mut self.audio.feed, &mut self.library]
  }

  fn feed(&self, key: FeedKey) -> &FeedStore {
    match key {
      FeedKey::Image => &self.image.feed,
      FeedKey::Video => &self.video.feed,
      FeedKey::Audio => &self.audio.feed,
      FeedKey::Library => &self.library,
    }
  }

  fn feed_mut(&mut self, key: FeedKey) -> &mut FeedStore {
    match key {
      FeedKey::Image => &mut self.image.feed,
      FeedKey::Video => &mut self.video.feed,
      FeedKey::Audio => &mut self.audio.feed,
      FeedKey::Library => &mut self.library,
    }
  }

  /// The references of the page that makes `kind`.
  fn refs(&self, kind: MediaKind) -> &References {
    match kind {
      MediaKind::Image => &self.image.refs,
      MediaKind::Video => &self.video.refs,
      MediaKind::Audio => &self.audio.refs,
    }
  }

  /// Opens `page`, closing the lightbox. Leaving a page stops its audio, like the webapp's
  /// players unmounting.
  fn navigate(&mut self, page: Page) {
    if page != self.page {
      self.player.stop();
    }
    self.page = page;
    self.lightbox = None;
  }

  fn request_prompt(&mut self, prompt_token: Option<String>) {
    if let Some(t) = prompt_token {
      if self.requested_prompts.insert(t.clone()) {
        self.backend.load_prompt(t);
      }
    }
  }

  fn open_login(&mut self) {
    if self.login.is_none() {
      self.login = Some(LoginDialog::default());
    }
  }

  /// The feed the page shows (and the top bar's toggles act on).
  fn page_feed(&self) -> Option<FeedKey> {
    match self.page {
      Page::CreateImage => Some(FeedKey::Image),
      Page::CreateVideo => Some(FeedKey::Video),
      Page::CreateAudio => Some(FeedKey::Audio),
      Page::Library => Some(FeedKey::Library),
      _ => None,
    }
  }

  // --- Frame -------------------------------------------------------------------------------

  fn timers(&mut self, ctx: &egui::Context) {
    let now = ctx.input(|i| i.time);
    if self.user.is_some() && now >= self.next_poll {
      self.next_poll = now + JOB_POLL_INTERVAL;
      self.backend.poll_jobs();
    }
    if self.user.is_some() && now >= self.next_credits {
      self.next_credits = now + CREDITS_INTERVAL;
      self.backend.refresh_credits();
    }
    if self.models_retry_at.is_some_and(|t| now >= t) {
      self.models_retry_at = None;
      for (modality, loaded) in MODALITIES.into_iter().zip([&self.catalog.image, &self.catalog.video, &self.catalog.audio]) {
        if loaded.is_empty() {
          self.backend.load_models(modality);
        }
      }
    }
    if let Some(delay) = next_timer_delay(cfg!(target_env = "ohos"), now, self.user.is_some(), self.next_poll, self.next_credits, self.models_retry_at, !self.pending_dialogs.is_empty()) {
      ctx.request_repaint_after(delay);
    }
  }

  fn account_view(&self) -> Account<'_> {
    Account { username: self.user.as_ref().map(|u| u.username.as_str()), display_name: self.user.as_ref().map(|u| u.display_name.as_str()).filter(|n| !n.is_empty()), credits: self.credits }
  }

  /// The title bar (on desktop) and the sidebar (both on the window chrome).
  fn shell(&mut self, ui: &mut Ui) {
    self.shell_with_titlebar(ui, !cfg!(target_env = "ohos"));
  }

  fn shell_with_titlebar(&mut self, ui: &mut Ui, show_titlebar: bool) {
    let account = self.account_view();
    let mark = self.brand_icon.clone();
    let mut actions = Vec::new();
    let chrome = egui::Frame::NONE.fill(theme::CHROME);
    if show_titlebar {
      egui::Panel::top("titlebar").exact_size(shell::TITLEBAR_HEIGHT).resizable(false).frame(chrome).show(ui, |ui| {
        actions.extend(shell::titlebar(ui, &account, &mark, self.branding.name));
      });
    }
    if self.sidebar_open {
      let top_inset = if show_titlebar { 0.0 } else { f32::from(shell::PANEL_GAP) };
      egui::Panel::left("sidebar").exact_size(shell::SIDEBAR_WIDTH).resizable(false).frame(chrome).show(ui, |ui| {
        actions.extend(shell::sidebar(ui, self.page, &account, top_inset));
      });
    }
    for action in actions {
      self.apply_shell_action(action);
    }
  }

  fn apply_shell_action(&mut self, action: ShellAction) {
    match action {
      ShellAction::Navigate(page) => {
        self.navigate(page);
        self.persist_now = true;
      },
      ShellAction::ToggleSidebar => {
        self.sidebar_open = !self.sidebar_open;
        self.persist_now = true;
      },
      ShellAction::SignIn => self.open_login(),
      ShellAction::SignOut => {
        self.backend.logout();
        self.settings_open = false;
      },
      ShellAction::OpenSettings => self.settings_open = true,
      ShellAction::SetViewMode(mode) => {
        self.view_mode = mode;
        self.persist_now = true;
      },
      ShellAction::SetAutoplay(on) => {
        self.autoplay = on;
        self.persist_now = true;
      },
      ShellAction::ToggleSelect => {
        if let Some(key) = self.page_feed() {
          let feed = self.feed_mut(key);
          feed.selecting = !feed.selecting;
          feed.selected.clear();
        }
      },
    }
  }

  /// The content panel: inset from the window edges with rounded corners, its header on top
  /// and the page below.
  fn page_ui(&mut self, ui: &mut Ui) {
    self.page_ui_with_compact_header(ui, cfg!(target_env = "ohos"));
  }

  fn page_ui_with_compact_header(&mut self, ui: &mut Ui, compact_header: bool) {
    let ctx = ui.ctx().clone();
    let gap = shell::PANEL_GAP;
    let margin = egui::Margin { left: if self.sidebar_open { 0 } else { gap }, right: gap, top: if compact_header { gap } else { 0 }, bottom: gap };
    // Only feeds with videos offer the preview autoplay toggle.
    let toggles = self.page_feed().map(|key| FeedToggles { mode: self.view_mode, selecting: self.feed(key).selecting, autoplay: matches!(key, FeedKey::Video | FeedKey::Library).then_some(self.autoplay) });
    let mut header_action = None;
    let mut open_page = None;
    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(theme::CHROME).inner_margin(margin)).show(ui, |ui| {
      let panel = egui::Frame::new().fill(theme::BG).stroke(theme::hairline()).corner_radius(shell::PANEL_RADIUS);
      panel.show(ui, |ui| {
        ui.set_min_size(ui.available_size());
        egui::Panel::top("page-header").exact_size(shell::HEADER_HEIGHT).resizable(false).frame(egui::Frame::NONE).show(ui, |ui| {
          let account = self.account_view();
          let compact = compact_header.then_some(CompactChrome { account: &account, mark: &self.brand_icon });
          header_action = shell::page_header(ui, self.page, toggles, self.branding.name, compact);
        });
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
          let mut env = env!(self, ctx);
          match self.page {
            Page::Home => open_page = other::home(ui, env.signed_in, env.requests, self.branding.name),
            Page::CreateImage => self.image.ui(ui, &mut env),
            Page::CreateVideo => self.video.ui(ui, &mut env),
            Page::CreateAudio => self.audio.ui(ui, &mut env),
            Page::Library => other::library(ui, &mut env, &mut self.library),
            page => other::coming_soon(ui, page),
          }
        });
      });
    });
    if let Some(action) = header_action {
      self.apply_shell_action(action);
    }
    if let Some(page) = open_page {
      self.navigate(page);
    }
    self.prefetch_prompts();
  }

  /// The list view and audio cards show prompt texts: fetch the records for the visible feed, a
  /// few at a time.
  fn prefetch_prompts(&mut self) {
    let Some(key) = self.page_feed() else {
      return;
    };
    let list = self.view_mode == ViewMode::List;
    let wanted: Vec<String> = self.feed(key).items.iter().filter(|i| list || i.kind == MediaKind::Audio).filter_map(|i| i.prompt_token.clone()).filter(|t| !self.requested_prompts.contains(t)).take(PROMPT_FETCHES_PER_FRAME).collect();
    for token in wanted {
      self.request_prompt(Some(token));
    }
  }

  fn overlays(&mut self, ctx: &egui::Context, _frame: Option<&eframe::Frame>) {
    if let Some((kind, token)) = self.lightbox.as_ref().map(|lb| (lb.kind, lb.token.clone())) {
      let key = if self.page == Page::Library { FeedKey::Library } else { FeedKey::of(kind) };
      let order = self.feed(key).ordered_tokens();
      match self.find_item(&token).cloned() {
        Some(item) => {
          let prompt = item.prompt_token.as_ref().and_then(|t| self.prompt_records.get(t));
          let actions = self.lightbox.as_mut().map(|lb| lb.show(ctx, &item, &order, prompt, &self.catalog, &mut self.cache, &mut self.player)).unwrap_or_default();
          for action in actions {
            self.lightbox_action(ctx, action, &item);
          }
        },
        None => self.lightbox = None,
      }
    }
    if let Some(picker) = &mut self.picker {
      for action in picker.show(ctx, &mut self.cache) {
        match action {
          PickerAction::Close => self.picker = None,
          PickerAction::LoadMore => {
            if let (Some(p), Some(user)) = (self.picker.as_mut(), self.user.as_ref()) {
              if !p.loading {
                p.loading = true;
                self.backend.load_library("picker".to_owned(), user.username.clone(), p.media_class(), p.next_page);
              }
            }
          },
          PickerAction::Confirm(picks) => {
            if let Some(p) = self.picker.take() {
              match p.page {
                MediaKind::Image => common::attach_from_library(&mut self.image.refs, p.kind, p.slot, picks),
                MediaKind::Video => common::attach_from_library(&mut self.video.refs, p.kind, p.slot, picks),
                MediaKind::Audio => self.audio.attach_from_library(&mut self.toasts, &self.catalog, p.kind, picks),
              }
            }
          },
        }
        if self.picker.is_none() {
          break;
        }
      }
    }
    if let Some(login) = &mut self.login {
      match login.show(ctx) {
        Some(LoginAction::Close) => self.login = None,
        Some(LoginAction::Password) => {
          login.busy = true;
          login.error = None;
          self.backend.login_with_password(login.username.trim().to_owned(), std::mem::take(&mut login.password));
        },
        Some(LoginAction::Browser) => {
          login.error = None;
          self.backend.login_with_browser();
        },
        Some(LoginAction::CancelBrowser) => {
          self.backend.cancel_browser_login();
          login.device = None;
        },
        None => {},
      }
    }
    if self.characters_modal.is_some() {
      let pending: Vec<String> = self.pending_characters.iter().map(|(_, n)| n.clone()).collect();
      let async_file_picker = self.services.file_dialog.is_some() || cfg!(target_env = "ohos");
      let actions = self.characters_modal.as_mut().map(|modal| modal.show(ctx, &self.characters, &pending, &mut self.cache, async_file_picker)).unwrap_or_default();
      for action in actions {
        match action {
          CharactersAction::Close => self.characters_modal = None,
          CharactersAction::Select { token, name } => {
            self.video.mention_character(&name, &token);
            self.characters_modal = None;
          },
          CharactersAction::Upload { ref_id, path } => self.backend.upload_file(ref_id, RefKind::Image, path),
          CharactersAction::PickReference => {
            let req = FileDialogRequest { kind: FileDialogKind::Open, title: Some("Select character reference image".to_owned()), filters: common::file_dialog_filters(&[RefKind::Image]), directory: None, file_name: None };
            self.start_file_dialog(req, PendingDialogTarget::CharacterReference);
          },
          CharactersAction::Create { image_token, name, description } => self.backend.create_character(image_token, name, description),
          CharactersAction::Edit { token, name, description } => self.backend.edit_character(token, name, description),
          CharactersAction::Delete { token, name } => self.backend.delete_character(token, name),
          CharactersAction::Preview(url) => self.preview = Some(url),
          CharactersAction::Toast(message) => self.toasts.error(message),
        }
        if self.characters_modal.is_none() {
          break;
        }
      }
    }
    #[cfg(not(target_env = "ohos"))]
    let provider_login_open = self.midjourney_login.is_some();
    #[cfg(target_env = "ohos")]
    let provider_login_open = false;
    if self.settings_open && !provider_login_open {
      let username = self.user.as_ref().map(|u| u.username.clone());
      let accounts = self.backend.accounts();
      let view = AccountsView { midjourney: accounts.midjourney_account(), fal_key_hint: accounts.fal_key_hint() };
      match settings_dialog(ctx, &mut self.enter_to_generate, username.as_deref(), self.credits, &view, &mut self.fal_key_input, self.backend.data_root(), &self.branding) {
        Some(SettingsAction::Close) => self.settings_open = false,
        Some(SettingsAction::SignOut) => {
          self.settings_open = false;
          self.backend.logout();
        },
        Some(SettingsAction::SignIn) => {
          self.settings_open = false;
          self.open_login();
        },
        Some(SettingsAction::Account(action)) => self.account_action(action),
        None => {},
      }
    }
    if let Some(provider) = self.provider_setup.filter(|_| !provider_login_open) {
      match setup_dialog(ctx, provider, &mut self.fal_key_input) {
        Some(SetupAction::Close) => self.provider_setup = None,
        Some(SetupAction::ConnectMidjourney) => {
          self.provider_setup = None;
          self.account_action(AccountAction::ConnectMidjourney);
        },
        Some(SetupAction::SaveFalKey) => {
          self.provider_setup = None;
          self.account_action(AccountAction::SaveFalKey);
        },
        None => {},
      }
    }
    #[cfg(not(target_env = "ohos"))]
    if let (Some(login), Some(frame)) = (&mut self.midjourney_login, _frame) {
      match login.show(ctx, frame) {
        Some(LoginEvent::Captured(cookies)) => {
          self.midjourney_login = None;
          self.backend.save_midjourney_login(cookies);
          self.toasts.success("Midjourney connected");
        },
        Some(LoginEvent::Closed) => self.midjourney_login = None,
        None => {},
      }
    }
    if let Some(url) = self.preview.clone() {
      let close = widgets::modal(ctx, Id::new("preview"), (ctx.content_rect().width() * 0.9).min(1100.0), |ui| {
        let bounds = egui::vec2(ui.available_width(), ctx.content_rect().height() * 0.8);
        match self.cache.get(ctx, &url) {
          crate::backend::media_cache::Lookup::Ready(t) => {
            let size = fit_inside(t.size_vec2(), bounds);
            ui.vertical_centered(|ui| ui.add(egui::Image::new(&t).fit_to_exact_size(size)));
          },
          _ => {
            ui.add_sized(bounds, egui::Spinner::new());
          },
        }
      });
      if close {
        self.preview = None;
      }
    }
  }

  /// Connects or disconnects a provider account.
  fn account_action(&mut self, action: AccountAction) {
    match action {
      #[cfg(not(target_env = "ohos"))]
      AccountAction::ConnectMidjourney => self.midjourney_login = Some(MidjourneyLogin::new(self.backend.data_root())),
      #[cfg(not(target_env = "ohos"))]
      AccountAction::DisconnectMidjourney => self.backend.disconnect_midjourney(),
      #[cfg(target_env = "ohos")]
      AccountAction::ConnectMidjourney | AccountAction::DisconnectMidjourney => self.toasts.error("Direct Midjourney accounts are unavailable on OpenHarmony."),
      AccountAction::SaveFalKey => match self.backend.accounts().set_fal_key(&self.fal_key_input) {
        Ok(()) => {
          self.fal_key_input.clear();
          self.toasts.success("FAL API key saved");
        },
        Err(err) => self.toasts.error(format!("Failed to save API key: {err}")),
      },
      AccountAction::RemoveFalKey => {
        if let Err(err) = self.backend.accounts().clear_fal_key() {
          self.toasts.error(format!("Failed to clear provider credential: {err}"));
        }
      },
    }
  }

  fn lightbox_action(&mut self, ctx: &egui::Context, action: LightboxAction, item: &FeedItem) {
    match action {
      LightboxAction::Close => self.lightbox = None,
      LightboxAction::Navigate(token) => {
        if let Some(next) = self.find_item(&token).cloned() {
          self.request_prompt(next.prompt_token);
        }
        for feed in self.feeds_mut() {
          if feed.find(&token).is_some() {
            feed.last_viewed = Some(token.clone());
          }
        }
        if let Some(lb) = &mut self.lightbox {
          lb.token = token;
        }
      },
      LightboxAction::Recreate => self.handle_request(ctx, AppRequest::Recreate { kind: item.kind, token: item.token.clone() }),
      LightboxAction::MakeVideo => self.handle_request(ctx, AppRequest::MakeVideo { token: item.token.clone() }),
      LightboxAction::Download => self.download(std::slice::from_ref(&item.token)),
      LightboxAction::Share => self.handle_request(ctx, AppRequest::Share(item.token.clone())),
      LightboxAction::Delete => {
        self.backend.delete_media(item.token.clone());
        self.lightbox = None;
      },
      LightboxAction::CopyPrompt(text) => self.handle_request(ctx, AppRequest::CopyText(text)),
      LightboxAction::Play(url) => {
        if self.services.open_url.is_some() || cfg!(target_env = "ohos") {
          if let Err(err) = services::open_url(ctx, &url) {
            self.toasts.error(format!("Couldn't open the video: {err}"));
          }
        } else {
          #[cfg(not(target_env = "ohos"))]
          if let Err(err) = open::that(&url) {
            self.toasts.error(format!("Couldn't open the video: {err}"));
          }
        }
      },
    }
  }
}

impl ArtcraftApp {
  fn tick(&mut self, ctx: &egui::Context) {
    services::sync_open_url(ctx, self.services.open_url.clone());
    self.poll_file_dialogs(ctx);
    for event in self.backend.drain() {
      self.handle_event(ctx, event);
    }
    self.timers(ctx);
  }

  fn draw(&mut self, ui: &mut Ui, frame: Option<&eframe::Frame>) {
    let ctx = ui.ctx().clone();
    services::sync_open_url(&ctx, self.services.open_url.clone());
    self.poll_file_dialogs(&ctx);
    self.cache.poll(&ctx);
    if let Some(err) = self.player.poll() {
      self.toasts.error(err);
    }
    let playing = [&self.video.refs, &self.image.refs].iter().flat_map(|r| r.audios.iter()).map(|r| r.id).find(|id| self.player.is_playing(&format!("ref:{id}")));
    crate::prompt_box::deck::set_playing_audio(&ctx, playing);
    self.shell(ui);
    self.page_ui(ui);
    for request in std::mem::take(&mut self.requests) {
      self.handle_request(&ctx, request);
    }
    self.overlays(&ctx, frame);
    self.toasts.show(&ctx);
    window::window_edges(&ctx);
    if let Some(shot) = &mut self.screenshot {
      shot.tick(&ctx);
    }
  }
}

impl ArtcraftApp {
  fn store(&self, storage: &mut dyn eframe::Storage) {
    let saved = Saved { page: self.page, enter_to_generate: self.enter_to_generate, view_mode: self.view_mode, autoplay: self.autoplay, sidebar_open: self.sidebar_open, image: self.image.settings.clone(), video: self.video.settings.clone(), audio: self.audio.settings.clone() };
    eframe::set_value(storage, STORAGE_KEY, &saved);
  }
}

impl eframe::App for ArtcraftApp {
  fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
    self.tick(ctx);
  }

  fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
    self.draw(ui, Some(&*frame));
    // A shell choice is written at once: the app can be closed from the system without an
    // orderly exit, so waiting for the periodic save would lose it.
    if std::mem::take(&mut self.persist_now) {
      if let Some(storage) = frame.storage_mut() {
        self.store(storage);
        storage.flush();
      }
    }
  }

  fn save(&mut self, storage: &mut dyn eframe::Storage) {
    self.store(storage);
  }

  fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
    theme::CHROME.to_normalized_gamma_f32()
  }
}

/// Diagnostics: `ARTCRAFT_SCREENSHOT=<file.png>` saves a screenshot once the window has settled
/// (and `ARTCRAFT_SCREENSHOT_EXIT=1` then closes the app), for checking the UI headlessly.
struct ScreenshotRequest {
  path: std::path::PathBuf,
  exit: bool,
  frames: u32,
  requested: bool,
}

impl ScreenshotRequest {
  /// Frames to wait before capturing (models, session and thumbnails get a moment to load).
  const SETTLE_SECS: f64 = 8.0;

  fn from_env() -> Option<Self> {
    let path = std::env::var_os("ARTCRAFT_SCREENSHOT")?.into();
    Some(Self { path, exit: std::env::var_os("ARTCRAFT_SCREENSHOT_EXIT").is_some(), frames: 0, requested: false })
  }

  fn tick(&mut self, ctx: &egui::Context) {
    self.frames += 1;
    ctx.request_repaint();
    if !self.requested && ctx.input(|i| i.time) >= Self::SETTLE_SECS {
      self.requested = true;
      let (path, exit, ctx) = (self.path.clone(), self.exit, ctx.clone());
      ctx.clone().request_screenshot(move |image| {
        let [w, h] = image.size;
        let pixels: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
        match image::RgbaImage::from_raw(w as u32, h as u32, pixels).map(|img| img.save(&path)) {
          Some(Ok(())) => log::info!("Saved a screenshot to {}", path.display()),
          other => log::error!("Couldn't save the screenshot: {other:?}"),
        }
        if exit {
          ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
      });
    }
  }
}

/// Next wakeup delay for [`ArtcraftApp::timers`]. On OpenHarmony, returns `None` when idle so the
/// UI loop sleeps at 0 Hz instead of waking every second and draining battery.
fn next_timer_delay(ohos: bool, now: f64, signed_in: bool, next_poll: f64, next_credits: f64, models_retry_at: Option<f64>, has_pending_dialogs: bool) -> Option<Duration> {
  if !ohos {
    return Some(Duration::from_secs(1));
  }
  let mut earliest: Option<f64> = models_retry_at;
  if signed_in {
    earliest = Some(earliest.map_or(next_poll, |t| t.min(next_poll)).min(next_credits));
  }
  if has_pending_dialogs {
    let dialog_poll = now + 0.25;
    earliest = Some(earliest.map_or(dialog_poll, |t| t.min(dialog_poll)));
  }
  earliest.map(|deadline| Duration::from_secs_f64((deadline - now).max(0.05)))
}

/// `artcraft_<token>.<ext>`, the extension taken from the URL.
fn file_name_for(item: &FeedItem) -> String {
  let fallback = match item.kind {
    MediaKind::Image => "png",
    MediaKind::Video => "mp4",
    MediaKind::Audio => "mp3",
  };
  let ext = item.full_url.rsplit('.').next().filter(|e| e.len() <= 4 && e.chars().all(|c| c.is_ascii_alphanumeric())).unwrap_or(fallback);
  format!("artcraft_{}.{ext}", item.token)
}

#[cfg(test)]
mod embedding_tests {
  use std::net::TcpListener;

  use egui_kittest::Harness;
  use egui_kittest::kittest::Queryable;

  use super::*;

  const BRANDING: Branding = Branding { name: "Visrune", icon_png: include_bytes!("../../crates/desktop/artcraft/icons/icon.png"), attribution: "Independent host attribution" };

  #[test]
  fn host_branding_and_storage_work_with_eframe_and_direct_egui() {
    // Keep requests on a reserved loopback port; never contact the production service.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    for direct_egui in [false, true] {
      let dir = tempfile::tempdir().unwrap();
      let root = dir.path().to_path_buf();
      std::fs::create_dir_all(root.join("settings")).unwrap();
      std::fs::create_dir_all(root.join("credentials")).unwrap();
      std::fs::write(root.join("settings/env_configs.json"), serde_json::json!({ "storyteller_host": "localhost", "storyteller_port": listener.local_addr().unwrap().port() }).to_string()).unwrap();
      // Prevent importing the developer's desktop session during this test.
      std::fs::write(root.join("credentials/native_session.json"), r#"{"session":"embedding-test"}"#).unwrap();
      let mut harness = Harness::builder().with_size(egui::vec2(1440.0, 900.0)).build_ui_state(
        |ui, app: &mut Option<ArtcraftApp>| {
          let Some(app) = app else {
            let cc = eframe::CreationContext::_new_kittest(ui.ctx().clone());
            let mut created = ArtcraftApp::with_branding(&cc, BRANDING, &root);
            created.page = Page::Home;
            created.settings_open = true;
            *app = Some(created);
            return; // Fonts are installed at the beginning of the next pass.
          };
          if direct_egui {
            app.show(ui.ctx());
          } else {
            let mut frame = eframe::Frame::_new_kittest();
            eframe::App::logic(app, ui.ctx(), &mut frame);
            eframe::App::ui(app, ui, &mut frame);
          }
        },
        None,
      );
      harness.run_steps(2);
      harness.get_by_label(&format!("Visrune native {}", std::env!("CARGO_PKG_VERSION")));
      harness.get_by_label(BRANDING.attribution);
      let app = harness.state().as_ref().unwrap();
      assert_eq!(app.backend.data_root(), root);
      assert_eq!(app.backend.accounts().fal_key(), None);
      app.backend.accounts().set_fal_key("host-test-key").unwrap();
      assert_eq!(std::fs::read_to_string(root.join("credentials/fal.api_key.txt")).unwrap(), "host-test-key");
      assert!(app.brand_icon.size()[0] > 1, "the host PNG was decoded");
    }
  }

  #[test]
  fn ohos_timer_delay_is_idle_when_signed_out_and_tracks_deadlines() {
    // Desktop preserves its 1 Hz timer tick.
    assert_eq!(next_timer_delay(false, 10.0, false, 15.0, 70.0, None, false), Some(Duration::from_secs(1)));
    // OHOS sleeps indefinitely (0 Hz) when signed out with no pending retry or file dialog.
    assert_eq!(next_timer_delay(true, 10.0, false, 15.0, 70.0, None, false), None);
    // OHOS wakes on the earliest scheduled deadline when signed in.
    assert_eq!(next_timer_delay(true, 10.0, true, 15.0, 70.0, None, false), Some(Duration::from_secs(5)));
    // Model retry schedules only until the retry timestamp.
    assert_eq!(next_timer_delay(true, 10.0, false, 15.0, 70.0, Some(25.0), false), Some(Duration::from_secs(15)));
    // Active non-blocking file dialogs poll gently until answered.
    assert_eq!(next_timer_delay(true, 10.0, false, 15.0, 70.0, None, true), Some(Duration::from_millis(250)));
  }

  #[test]
  fn compact_header_omits_titlebar_and_routes_host_services() {
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("settings")).unwrap();
    std::fs::create_dir_all(root.join("credentials")).unwrap();
    std::fs::write(root.join("settings/env_configs.json"), serde_json::json!({ "storyteller_host": "localhost", "storyteller_port": listener.local_addr().unwrap().port() }).to_string()).unwrap();
    std::fs::write(root.join("credentials/native_session.json"), r#"{"session":"services-test"}"#).unwrap();

    let opened_urls = Arc::new(Mutex::new(Vec::<String>::new()));
    let opened_urls_hook = Arc::clone(&opened_urls);
    let dialog_requests = Arc::new(Mutex::new(Vec::<FileDialogRequest>::new()));
    let dialog_requests_hook = Arc::clone(&dialog_requests);
    let titlebar_delta = Arc::new(Mutex::new(None::<f32>));
    let titlebar_delta_rec = Arc::clone(&titlebar_delta);

    let mut harness = Harness::builder().with_size(egui::vec2(1280.0, 800.0)).build_ui_state(
      move |ui, app: &mut Option<ArtcraftApp>| {
        let Some(app) = app else {
          let cc = eframe::CreationContext::_new_kittest(ui.ctx().clone());
          let opened = Arc::clone(&opened_urls_hook);
          let reqs = Arc::clone(&dialog_requests_hook);
          let services = Services {
            file_dialog: Some(Box::new(move |req| {
              reqs.lock().unwrap().push(req);
              let (tx, rx) = mpsc::channel();
              let _ = tx.send(Ok(Vec::new()));
              rx
            })),
            open_url: Some(Arc::new(move |url| {
              opened.lock().unwrap().push(url.to_owned());
              Ok(())
            })),
          };
          let mut created = ArtcraftApp::with_branding(&cc, BRANDING, &root).with_services(services);
          created.page = Page::CreateImage;
          *app = Some(created);
          return;
        };
        app.tick(ui.ctx());
        let before = ui.available_rect_before_wrap().top();
        app.shell_with_titlebar(ui, false);
        let after = ui.available_rect_before_wrap().top();
        *titlebar_delta_rec.lock().unwrap() = Some(after - before);
        app.page_ui_with_compact_header(ui, true);
      },
      None,
    );
    harness.run_steps(2);
    // Compact OHOS mode skips the 40px window title bar so the shell consumes 0px vertically.
    assert_eq!(*titlebar_delta.lock().unwrap(), Some(0.0));
    assert!(harness.query_all_by_label("Sign in").next().is_some(), "Sign in action must remain accessible");

    // Verify open_url hook is active on the context and receives PlayExternally requests.
    services::open_url(&harness.ctx, "https://example.com/test").unwrap();
    assert_eq!(opened_urls.lock().unwrap().as_slice(), ["https://example.com/test"]);

    // Verify async file_dialog hook receives PickFiles requests without blocking.
    let ctx = harness.ctx.clone();
    let app = harness.state_mut().as_mut().unwrap();
    app.handle_request(&ctx, AppRequest::PickFiles { kinds: vec![RefKind::Image], multiple: true, target: FilePickTarget::ImageRefs { max_images: 4 } });
    assert_eq!(dialog_requests.lock().unwrap().len(), 1);
    assert_eq!(dialog_requests.lock().unwrap()[0].kind, FileDialogKind::OpenMany);
    app.poll_file_dialogs(&ctx);
    assert!(app.pending_dialogs.is_empty());
  }
}
