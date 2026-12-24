#![allow(dead_code)]

use std::{
    fs,
    rc::Rc,
    sync::{Arc, OnceLock},
};

use hn_api::{HnClient, types::Item};
use octorust::types::{ContentFile, FullRepository};
use reqwest::Url;
use tokio::runtime::Runtime;
use trustfall::{
    FieldValue,
    provider::{
        Adapter, AsVertex, ContextIterator, ContextOutcomeIterator, EdgeParameters,
        ResolveEdgeInfo, ResolveInfo, VertexIterator, field_property, resolve_property_with,
    },
};

use crate::{
    actions_parser::{get_env_for_run_step, get_jobs_in_workflow_file, get_steps_in_job},
    pagers::{CratesPager, WorkflowsPager},
    util::{Pager, get_owner_and_repo},
    vertex::{Repository, Vertex},
};

const USER_AGENT: &str = "demo-hytradboi (github.com/obi1kenobi/trustfall)";

static HN_CLIENT: OnceLock<HnClient> = OnceLock::new();

fn get_hn_client() -> &'static HnClient {
    HN_CLIENT.get_or_init(|| HnClient::init().unwrap())
}

static CRATES_CLIENT: OnceLock<consecrates::Client> = OnceLock::new();

fn get_crates_client() -> &'static consecrates::Client {
    CRATES_CLIENT.get_or_init(|| consecrates::Client::new(USER_AGENT))
}

static GITHUB_CLIENT: OnceLock<octorust::Client> = OnceLock::new();

fn get_github_client() -> &'static octorust::Client {
    GITHUB_CLIENT.get_or_init(|| {
        octorust::Client::new(
            USER_AGENT,
            Some(octorust::auth::Credentials::Token(std::env::var("GITHUB_TOKEN").unwrap_or_else(
                |_| {
                    fs::read_to_string("./localdata/gh_token")
                        .expect("could not find creds file")
                        .trim()
                        .to_string()
                },
            ))),
        )
        .unwrap()
    })
}

static REPOS_CLIENT: OnceLock<octorust::repos::Repos> = OnceLock::new();

fn get_repos_client() -> &'static octorust::repos::Repos {
    REPOS_CLIENT.get_or_init(|| octorust::repos::Repos::new(get_github_client().clone()))
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

fn get_runtime() -> &'static Runtime {
    RUNTIME
        .get_or_init(|| tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap())
}

pub struct DemoAdapter;

impl DemoAdapter {
    pub fn new() -> Self {
        Self
    }

    fn front_page(&self) -> VertexIterator<'static, Vertex> {
        self.top(Some(30))
    }

    fn top(&self, max: Option<usize>) -> VertexIterator<'static, Vertex> {
        let iterator = get_hn_client()
            .get_top_stories()
            .unwrap()
            .into_iter()
            .take(max.unwrap_or(usize::MAX))
            .filter_map(|id| match get_hn_client().get_item(id) {
                Ok(maybe_item) => maybe_item.map(|item| item.into()),
                Err(e) => {
                    eprintln!("Got an error while fetching item: {e}");
                    None
                }
            });

        Box::new(iterator)
    }

    fn latest_stories(&self, max: Option<usize>) -> VertexIterator<'static, Vertex> {
        // Unfortunately, the HN crate we're using doesn't support getting the new stories,
        // so we're doing it manually here.
        let story_ids: Vec<u32> =
            reqwest::blocking::get("https://hacker-news.firebaseio.com/v0/newstories.json")
                .unwrap()
                .json()
                .unwrap();

        let iterator = story_ids
            .into_iter()
            .take(max.unwrap_or(usize::MAX))
            .map(move |id| get_hn_client().get_item(id))
            .filter_map(|res| match res {
                Ok(maybe_item) => maybe_item.map(|item| item.into()),
                Err(e) => {
                    eprintln!("Got an error while fetching item: {e}");
                    None
                }
            });

        Box::new(iterator)
    }

    fn user(&self, username: &str) -> VertexIterator<'static, Vertex> {
        match get_hn_client().get_user(username) {
            Ok(Some(user)) => {
                // Found a user by that name.
                let vertex = Vertex::from(user);
                Box::new(std::iter::once(vertex))
            }
            Ok(None) => {
                // The request succeeded but did not find a user by that name.
                Box::new(std::iter::empty())
            }
            Err(e) => {
                eprintln!("Got an error while getting user profile for user {username}: {e}",);
                Box::new(std::iter::empty())
            }
        }
    }

    fn most_downloaded_crates(&self) -> VertexIterator<'static, Vertex> {
        Box::new(CratesPager::new(get_crates_client()).into_iter().map(|x| x.into()))
    }
}

macro_rules! impl_item_property {
    ($contexts:ident, $attr:ident) => {
        Box::new($contexts.map(|ctx| {
            let value = ctx
                .active_vertex()
                .map(|t| {
                    if let Some(s) = t.as_story() {
                        s.$attr.clone()
                    } else if let Some(j) = t.as_job() {
                        j.$attr.clone()
                    } else if let Some(c) = t.as_comment() {
                        c.$attr.clone()
                    } else {
                        unreachable!()
                    }
                })
                .into();

            (ctx, value)
        }))
    };
}

impl<'a> Adapter<'a> for DemoAdapter {
    type Vertex = Vertex;

    fn resolve_starting_vertices(
        &self,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        _resolve_info: &ResolveInfo,
    ) -> VertexIterator<'a, Self::Vertex> {
        match edge_name.as_ref() {
            "HackerNewsFrontPage" => self.front_page(),
            "HackerNewsTop" => {
                let max = parameters.get("max").map(|v| v.as_u64().unwrap() as usize);
                self.top(max)
            }
            "HackerNewsLatestStories" => {
                let max = parameters.get("max").map(|v| v.as_u64().unwrap() as usize);
                self.latest_stories(max)
            }
            "HackerNewsUser" => {
                let username_value = parameters["name"].as_str().unwrap();
                self.user(username_value)
            }
            "MostDownloadedCrates" => self.most_downloaded_crates(),
            _ => unreachable!(),
        }
    }

    fn resolve_property<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextIterator<'a, V>,
        type_name: &Arc<str>,
        property_name: &Arc<str>,
        _resolve_info: &ResolveInfo,
    ) -> ContextOutcomeIterator<'a, V, FieldValue> {
        match (type_name.as_ref(), property_name.as_ref()) {
            (_, "__typename") => Box::new(contexts.map(|ctx| {
                let value = match ctx.active_vertex() {
                    Some(vertex) => vertex.typename().into(),
                    None => FieldValue::Null,
                };

                (ctx, value)
            })),

            // properties on HackerNewsItem and its implementers
            (
                "HackerNewsItem" | "HackerNewsStory" | "HackerNewsJob" | "HackerNewsComment",
                "id",
            ) => impl_item_property!(contexts, id),
            (
                "HackerNewsItem" | "HackerNewsStory" | "HackerNewsJob" | "HackerNewsComment",
                "unixTime",
            ) => {
                impl_item_property!(contexts, time)
            }

            // properties on HackerNewsJob
            ("HackerNewsJob", "score") => {
                resolve_property_with(contexts, field_property!(as_job, score))
            }
            ("HackerNewsJob", "title") => {
                resolve_property_with(contexts, field_property!(as_job, title))
            }
            ("HackerNewsJob", "url") => {
                resolve_property_with(contexts, field_property!(as_job, url))
            }

            // properties on HackerNewsStory
            ("HackerNewsStory", "byUsername") => {
                resolve_property_with(contexts, field_property!(as_story, by))
            }
            ("HackerNewsStory", "text") => {
                resolve_property_with(contexts, field_property!(as_story, text))
            }
            ("HackerNewsStory", "commentsCount") => {
                resolve_property_with(contexts, field_property!(as_story, descendants))
            }
            ("HackerNewsStory", "score") => {
                resolve_property_with(contexts, field_property!(as_story, score))
            }
            ("HackerNewsStory", "title") => {
                resolve_property_with(contexts, field_property!(as_story, title))
            }
            ("HackerNewsStory", "url") => {
                resolve_property_with(contexts, field_property!(as_story, url))
            }

            // properties on HackerNewsComment
            ("HackerNewsComment", "byUsername") => {
                resolve_property_with(contexts, field_property!(as_comment, by))
            }
            ("HackerNewsComment", "text") => {
                resolve_property_with(contexts, field_property!(as_comment, text))
            }
            ("HackerNewsComment", "childCount") => resolve_property_with(
                contexts,
                field_property!(as_comment, kids, {
                    kids.as_ref().map(|v| v.len() as u64).unwrap_or(0).into()
                }),
            ),

            // properties on HackerNewsUser
            ("HackerNewsUser", "id") => {
                resolve_property_with(contexts, field_property!(as_user, id))
            }
            ("HackerNewsUser", "karma") => {
                resolve_property_with(contexts, field_property!(as_user, karma))
            }
            ("HackerNewsUser", "about") => {
                resolve_property_with(contexts, field_property!(as_user, about))
            }
            ("HackerNewsUser", "unixCreatedAt") => {
                resolve_property_with(contexts, field_property!(as_user, created))
            }
            ("HackerNewsUser", "delay") => {
                resolve_property_with(contexts, field_property!(as_user, delay))
            }

            // properties on Crate
            ("Crate", "name") => resolve_property_with(contexts, field_property!(as_crate, name)),
            ("Crate", "latestVersion") => {
                resolve_property_with(contexts, field_property!(as_crate, max_version))
            }

            // properties on Webpage
            ("Webpage" | "Repository" | "GitHubRepository", "url") => {
                resolve_property_with(contexts, |vertex| {
                    vertex.as_webpage().expect("not a Webpage").into()
                })
            }

            // properties on GitHubRepository
            ("GitHubRepository", "owner") => resolve_property_with(contexts, |vertex| {
                let repo = vertex.as_github_repository().expect("not a GitHubRepository");
                let (owner, _) = get_owner_and_repo(repo);
                owner.into()
            }),
            ("GitHubRepository", "name") => {
                resolve_property_with(contexts, field_property!(as_github_repository, name))
            }
            ("GitHubRepository", "fullName") => {
                resolve_property_with(contexts, field_property!(as_github_repository, full_name))
            }
            ("GitHubRepository", "lastModified") => resolve_property_with(
                contexts,
                field_property!(as_github_repository, updated_at, {
                    updated_at.map(|value| value.timestamp()).into()
                }),
            ),

            // properties on GitHubWorkflow
            ("GitHubWorkflow", "name") => resolve_property_with(
                contexts,
                field_property!(as_github_workflow, workflow, { workflow.name.as_str().into() }),
            ),
            ("GitHubWorkflow", "path") => resolve_property_with(
                contexts,
                field_property!(as_github_workflow, workflow, { workflow.path.as_str().into() }),
            ),

            // properties on GitHubActionsJob
            ("GitHubActionsJob", "name") => {
                resolve_property_with(contexts, field_property!(as_github_actions_job, name))
            }
            ("GitHubActionsJob", "runsOn") => {
                resolve_property_with(contexts, field_property!(as_github_actions_job, runs_on))
            }

            // properties on GitHubActionsStep and its implementers
            (
                "GitHubActionsStep" | "GitHubActionsImportedStep" | "GitHubActionsRunStep",
                "name",
            ) => resolve_property_with(contexts, |vertex| {
                vertex.as_github_actions_step().expect("not a step").into()
            }),

            // properties on GitHubActionsImportedStep
            ("GitHubActionsImportedStep", "uses") => resolve_property_with(
                contexts,
                field_property!(as_github_actions_imported_step, uses),
            ),

            // properties on GitHubActionsRunStep
            ("GitHubActionsRunStep", "run") => {
                resolve_property_with(contexts, field_property!(as_github_actions_run_step, run))
            }

            // properties on NameValuePair
            ("NameValuePair", "name") => resolve_property_with(contexts, |vertex| {
                vertex.as_name_value_pair().expect("not a NameValuePair").0.clone().into()
            }),
            ("NameValuePair", "value") => resolve_property_with(contexts, |vertex| {
                vertex.as_name_value_pair().expect("not a NameValuePair").0.clone().into()
            }),
            _ => unreachable!(),
        }
    }

    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextIterator<'a, V>,
        type_name: &Arc<str>,
        edge_name: &Arc<str>,
        _parameters: &EdgeParameters,
        _resolve_info: &ResolveEdgeInfo,
    ) -> ContextOutcomeIterator<'a, V, VertexIterator<'a, Self::Vertex>> {
        match (type_name.as_ref(), edge_name.as_ref()) {
            ("HackerNewsStory", "byUser") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => {
                        let story = vertex.as_story().unwrap();
                        let author = story.by.as_str();
                        match get_hn_client().get_user(author) {
                            Ok(None) => Box::new(std::iter::empty()), // no known author
                            Ok(Some(user)) => Box::new(std::iter::once(user.into())),
                            Err(e) => {
                                eprintln!(
                                    "API error while fetching story {} author \"{}\": {}",
                                    story.id, author, e
                                );
                                Box::new(std::iter::empty())
                            }
                        }
                    }
                };

                (ctx, neighbors)
            })),
            ("HackerNewsStory", "comment") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => {
                        let story = vertex.as_story().unwrap();
                        let comment_ids = story.kids.clone().unwrap_or_default();
                        let story_id = story.id;

                        let neighbors_iter =
                            comment_ids.into_iter().filter_map(move |comment_id| {
                                match get_hn_client().get_item(comment_id) {
                                    Ok(None) => None,
                                    Ok(Some(item)) => {
                                        if let Item::Comment(comment) = item {
                                            Some(comment.into())
                                        } else {
                                            unreachable!()
                                        }
                                    }
                                    Err(e) => {
                                        eprintln!(
                                            "API error while fetching story {story_id} comment {comment_id}: {e}",
                                        );
                                        None
                                    }
                                }
                            });

                        Box::new(neighbors_iter)
                    }
                };

                (ctx, neighbors)
            })),
            ("HackerNewsStory", "link") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => {
                        let story = vertex.as_story().unwrap();
                        Box::new(
                            story
                                .url
                                .as_ref()
                                .and_then(|url| resolve_url(url.as_str()))
                                .into_iter(),
                        )
                    }
                };

                (ctx, neighbors)
            })),
            ("HackerNewsJob", "link") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => {
                        let job = vertex.as_job().unwrap();
                        Box::new(
                            job.url
                                .as_ref()
                                .and_then(|url| resolve_url(url.as_str()))
                                .into_iter(),
                        )
                    }
                };

                (ctx, neighbors)
            })),
            ("HackerNewsComment", "byUser") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => {
                        let comment = vertex.as_comment().unwrap();
                        let author = comment.by.as_str();
                        match get_hn_client().get_user(author) {
                            Ok(None) => Box::new(std::iter::empty()), // no known author
                            Ok(Some(user)) => Box::new(std::iter::once(user.into())),
                            Err(e) => {
                                eprintln!(
                                    "API error while fetching comment {} author \"{}\": {}",
                                    comment.id, author, e
                                );
                                Box::new(std::iter::empty())
                            }
                        }
                    }
                };

                (ctx, neighbors)
            })),
            ("HackerNewsComment", "parent") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex().cloned();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => {
                        let comment = vertex.as_comment().unwrap();
                        let comment_id = comment.id;
                        let parent_id = comment.parent;

                        match get_hn_client().get_item(parent_id) {
                            Ok(None) => Box::new(std::iter::empty()),
                            Ok(Some(item)) => Box::new(std::iter::once(item.into())),
                            Err(e) => {
                                eprintln!(
                                    "API error while fetching comment {comment_id} parent {parent_id}: {e}",
                                );
                                Box::new(std::iter::empty())
                            }
                        }
                    }
                };

                (ctx, neighbors)
            })),
            ("HackerNewsComment", "topmostAncestor") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex().cloned();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => {
                        let comment = vertex.as_comment().unwrap();
                        let mut comment_id = comment.id;
                        let mut parent_id = comment.parent;
                        loop {
                            match get_hn_client().get_item(parent_id) {
                                Ok(None) => break Box::new(std::iter::empty()),
                                Ok(Some(item)) => match item {
                                    Item::Story(s) => break Box::new(std::iter::once(s.into())),
                                    Item::Job(j) => break Box::new(std::iter::once(j.into())),
                                    Item::Comment(c) => {
                                        comment_id = c.id;
                                        parent_id = c.parent;
                                    }
                                    Item::Poll(..) | Item::Pollopt(..) => {
                                        // Not supported, because HackerNews doesn't really
                                        // run polls anymore, even though the API still supports them.
                                        break Box::new(std::iter::empty());
                                    }
                                },
                                Err(e) => {
                                    eprintln!(
                                        "API error while fetching comment {comment_id} parent {parent_id}: {e}",
                                    );
                                    break Box::new(std::iter::empty());
                                }
                            }
                        }
                    }
                };

                (ctx, neighbors)
            })),
            ("HackerNewsComment", "reply") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex().cloned();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => {
                        let comment = vertex.as_comment().unwrap();
                        let comment_id = comment.id;
                        let reply_ids = comment.kids.clone().unwrap_or_default();

                        Box::new(reply_ids.into_iter().filter_map(move |reply_id| {
                            match get_hn_client().get_item(reply_id) {
                                Ok(None) => None,
                                Ok(Some(item)) => {
                                    if let Item::Comment(c) = item {
                                        Some(c.into())
                                    } else {
                                        unreachable!()
                                    }
                                }
                                Err(e) => {
                                    eprintln!(
                                        "API error while fetching comment {comment_id} reply {reply_id}: {e}",
                                    );
                                    None
                                }
                            }
                        }))
                    }
                };

                (ctx, neighbors)
            })),
            ("HackerNewsUser", "submitted") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex().cloned();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => {
                        let user = vertex.as_user().unwrap();
                        let submitted_ids = user.submitted.clone();

                        Box::new(submitted_ids.into_iter().filter_map(move |submission_id| {
                            match get_hn_client().get_item(submission_id) {
                                Ok(None) => None,
                                Ok(Some(item)) => Some(item.into()),
                                Err(e) => {
                                    eprintln!(
                                        "API error while fetching submitted item {submission_id}: {e}",
                                    );
                                    None
                                }
                            }
                        }))
                    }
                };

                (ctx, neighbors)
            })),
            ("Crate", "repository") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex().cloned();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => {
                        let cr = vertex.as_crate().unwrap();
                        match cr.repository.as_ref() {
                            None => Box::new(std::iter::empty()),
                            Some(repo) => {
                                let vertex = resolve_url(repo.as_str());
                                Box::new(vertex.into_iter())
                            }
                        }
                    }
                };

                (ctx, neighbors)
            })),
            ("GitHubRepository", "workflows") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex().cloned();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => Box::new(
                        WorkflowsPager::new(get_github_client().clone(), vertex, get_runtime())
                            .into_iter()
                            .map(|x| x.into()),
                    ),
                };

                (ctx, neighbors)
            })),
            ("GitHubWorkflow", "jobs") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex().cloned();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(vertex) => {
                        let workflow = vertex.as_github_workflow().unwrap();
                        let path = workflow.workflow.path.as_ref();
                        let repo = workflow.repo.as_ref();
                        let workflow_content = get_repo_file_content(repo, path);
                        match workflow_content {
                            None => Box::new(std::iter::empty()),
                            Some(content) => {
                                let content = Rc::new(content);
                                get_jobs_in_workflow_file(content)
                            }
                        }
                    }
                };

                (ctx, neighbors)
            })),
            ("GitHubActionsJob", "step") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex().cloned();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(Vertex::GitHubActionsJob(job)) => get_steps_in_job(job),
                    _ => unreachable!(),
                };

                (ctx, neighbors)
            })),
            ("GitHubActionsRunStep", "env") => Box::new(contexts.map(|ctx| {
                let vertex = ctx.active_vertex().cloned();
                let neighbors: VertexIterator<'a, Self::Vertex> = match vertex {
                    None => Box::new(std::iter::empty()),
                    Some(Vertex::GitHubActionsRunStep(s)) => get_env_for_run_step(s),
                    _ => unreachable!(),
                };

                (ctx, neighbors)
            })),
            _ => unreachable!("{} {}", type_name.as_ref(), edge_name.as_ref()),
        }
    }

    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextIterator<'a, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        _resolve_info: &ResolveInfo,
    ) -> ContextOutcomeIterator<'a, V, bool> {
        let type_name = type_name.clone();
        let coerce_to_type = coerce_to_type.clone();
        let iterator = contexts.map(move |ctx| {
            let vertex = match ctx.active_vertex() {
                Some(t) => t,
                None => return (ctx, false),
            };

            // Possible optimization here:
            // This "match" is loop-invariant, and can be hoisted outside the map() call
            // at the cost of a bit of code repetition.

            let can_coerce = match (type_name.as_ref(), coerce_to_type.as_ref()) {
                ("HackerNewsItem", "HackerNewsJob") => vertex.as_job().is_some(),
                ("HackerNewsItem", "HackerNewsStory") => vertex.as_story().is_some(),
                ("HackerNewsItem", "HackerNewsComment") => vertex.as_comment().is_some(),
                ("Webpage", "Repository") => vertex.as_repository().is_some(),
                ("Webpage", "GitHubRepository") => vertex.as_github_repository().is_some(),
                ("Repository", "GitHubRepository") => vertex.as_github_repository().is_some(),
                ("GitHubActionsStep", "GitHubActionsImportedStep") => {
                    vertex.as_github_actions_imported_step().is_some()
                }
                ("GitHubActionsStep", "GitHubActionsRunStep") => {
                    vertex.as_github_actions_run_step().is_some()
                }
                unhandled => unreachable!("{:?}", unhandled),
            };

            (ctx, can_coerce)
        });

        Box::new(iterator)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RepositoryLink {
    GitHub { owner: String, repo: String },
    GitLab,
}

fn parse_repository_link(url: &str) -> Option<RepositoryLink> {
    let parsed;
    let (host, path) = if let Some(remote) = url.strip_prefix("git@") {
        // Git's scp-style shorthand (git@host:owner/repo.git) isn't a URL.
        remote.split_once(':')?
    } else {
        parsed = Url::parse(url).ok()?;
        if !matches!(
            parsed.scheme(),
            "http" | "https" | "ssh" | "git" | "git+http" | "git+https" | "git+ssh" | "ssh+git"
        ) {
            return None;
        }
        (parsed.host_str()?, parsed.path())
    };

    // Only recognize owner/repo links. A deeper path can point inside a repository
    // even when it ends in .git, as in owner/repo/tree/main.git.
    let path = path.strip_prefix('/').unwrap_or(path);
    let (owner, repo) = path.trim_end_matches('/').split_once('/')?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }

    match host {
        "github.com" => Some(RepositoryLink::GitHub { owner: owner.into(), repo: repo.into() }),
        "gitlab.com" => Some(RepositoryLink::GitLab),
        _ => None,
    }
}

fn resolve_url(url: &str) -> Option<Vertex> {
    match parse_repository_link(url) {
        Some(RepositoryLink::GitHub { owner, repo }) => {
            let future = get_repos_client().get(&owner, &repo);
            match get_runtime().block_on(future) {
                Ok(repo) => Some(Repository::new(url.to_string(), Rc::new(repo.body)).into()),
                Err(e) => {
                    eprintln!("Error getting repository information for url {url}: {e}");
                    None
                }
            }
        }
        Some(RepositoryLink::GitLab) => Some(Vertex::Repository(Rc::from(url))),
        None => Some(Vertex::Webpage(Rc::from(url))),
    }
}

fn get_repo_file_content(repo: &FullRepository, path: &str) -> Option<ContentFile> {
    let (owner, repo_name) = get_owner_and_repo(repo);
    let main_branch = repo.default_branch.as_ref();

    match get_runtime().block_on(get_repos_client().get_content_file(
        owner,
        repo_name,
        path,
        main_branch,
    )) {
        Ok(content) => Some(content.body),
        Err(e) => {
            eprintln!(
                "Error getting repo {owner}/{repo_name} branch {main_branch} file {path}: {e}",
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RepositoryLink, parse_repository_link};

    #[test]
    fn github_links_identify_the_owner_and_repository() {
        let expected = Some(RepositoryLink::GitHub { owner: "a".into(), repo: "b".into() });
        for url in [
            "https://github.com/a/b",
            "http://github.com/a/b/",
            "https://github.com/a/b.git/",
            "https://GITHUB.COM/a/b?tab=readme#usage",
            "ssh://git@github.com/a/b.git",
            "git://github.com/a/b.git",
            "git+http://github.com/a/b.git",
            "git+https://github.com/a/b.git",
            "git+ssh://git@github.com/a/b.git",
            "ssh+git://git@github.com/a/b.git",
            "git@github.com:a/b.git",
            "git@github.com:/a/b.git",
        ] {
            assert_eq!(parse_repository_link(url), expected, "{url}");
        }
    }

    #[test]
    fn gitlab_links_identify_a_generic_repository() {
        for url in ["https://gitlab.com/a/b", "git@gitlab.com:a/b.git"] {
            assert_eq!(parse_repository_link(url), Some(RepositoryLink::GitLab), "{url}");
        }
    }

    #[test]
    fn other_links_remain_webpages() {
        for url in [
            "https://example.org/github.com/repo",
            "https://github.com.example.org/a/b",
            "git@example.org:a/b.git",
            "git@github.com/a/b.git",
            "https://github.com:bad-port/a/b",
            "ssh:///a/b",
            "file://github.com/a/b",
            "https://github.com/a",
            "https://github.com//b",
            "https://github.com//a/b",
            "https://github.com/a/.git",
            "https://github.com/a/b/issues/1",
            "https://github.com/a/b/tree/main.git",
            "https://gitlab.com/a/b/c.git",
        ] {
            assert_eq!(parse_repository_link(url), None, "{url}");
        }
    }
}
