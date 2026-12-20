//! Descriptions: what clients have written about a resource, in Turtle, which is kept as it is.

use hyper::Method;
use hyper::header::{CONTENT_TYPE, ETAG, IF_MATCH, LINK};
use hyper::http::request::Parts;

use crate::answer::{Answer, text};
use crate::{Descriptions, Resource, Settings, State};

pub const TURTLE: &str = "text/turtle";

/// The path of the resource whose description would be at `path`.
pub fn described_at(path: &str) -> Option<&str> {
    path.strip_suffix(".desc")
}

impl Resource {
    /// Where the description of the resource at `path` is, if it has one.
    pub fn description_place(&self, path: &str, settings: &Settings) -> Option<String> {
        let is_turtle = !self.container && self.media_type.starts_with(TURTLE);
        match settings.descriptions {
            _ if settings.links_apart => None,
            Descriptions::None => None,
            Descriptions::OfTurtleItself if is_turtle => Some(path.to_owned()),
            _ => Some(format!("{path}.desc")),
        }
    }

    fn description_etag(&self) -> String {
        format!("\"described{}\"", self.description_version)
    }
}

impl State {
    /// Serves the description of the resource at `path`, or replaces it.
    pub fn described(&mut self, request: &Parts, path: &str, body: &[u8]) -> Answer {
        let settings = &self.settings;
        let is_read = matches!(request.method, Method::GET | Method::HEAD);
        let status = if is_read {
            settings.description_status
        } else {
            settings.description_write_status
        };
        if let Some(status) = status {
            return Answer::status(status);
        }
        let Some(resource) = self.resources.get_mut(path) else {
            return Answer::status(404);
        };
        let etag = resource.description_etag();
        if is_read {
            let mut answer = Answer::status(200)
                .header(CONTENT_TYPE, settings.description_type)
                .header(ETAG, etag);
            if settings.says_what_is_described {
                answer = answer.header(LINK, format!(r#"<{path}>; rel="describes""#));
            }
            return answer.body(resource.description.clone());
        }
        if request.method != Method::PUT {
            return Answer::status(405);
        }
        if text(request, CONTENT_TYPE) != Some(TURTLE) {
            return Answer::status(415);
        }
        match text(request, IF_MATCH) {
            None => return Answer::status(428),
            Some(wanted) if wanted != etag => return Answer::status(412),
            Some(_) => {}
        }
        if !settings.forgets_descriptions {
            resource.description = String::from_utf8_lossy(body).into_owned();
        }
        self.versions += 1;
        resource.description_version = self.versions;
        Answer::status(204).header(ETAG, resource.description_etag())
    }
}
