use worker::{Request, Response, RouteContext, Result, Headers};
use crate::error::AppError;

pub async fn serve_image(_req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let user_id = ctx.param("user_id")
        .ok_or_else(|| AppError::BadRequest("Missing user_id parameter".to_string()))?
        .to_string();
    let image_id = ctx.param("image_id")
        .ok_or_else(|| AppError::BadRequest("Missing image_id parameter".to_string()))?
        .to_string();
    
    let env = ctx.env;
    
    let r2_key = format!("{}/{}", user_id, image_id);
    let r2 = env.bucket("IMAGES")
        .map_err(|e| AppError::InternalError(format!("Failed to get R2 bucket: {}", e)))?;
    
    let object = r2.get(&r2_key)
        .execute()
        .await
        .map_err(|e| AppError::InternalError(format!("Failed to get image from R2: {}", e)))?;
    
    match object {
        Some(object) => {
            let headers = Headers::new();
            let kind = object.http_metadata().content_type;
            headers.set("Content-Type", kind.as_deref().filter(|kind| kind.starts_with("image/")).unwrap_or("image/png"))?;
            headers.set("Cache-Control", caching(&user_id))?;
            headers.set("X-Content-Type-Options", "nosniff")?;
            let body = object.body()
                .ok_or_else(|| AppError::InternalError("Image has no body".to_string()))?;
            Ok(Response::from_body(body.response_body()?)?.with_headers(headers))
        }
        None => {
            AppError::NotFound(format!("Image not found: {}", r2_key)).to_response()
        }
    }
}

/// How long a picture may be kept on its way. One that is given to its maker alone is kept nowhere but with them.
fn caching(folder: &str) -> &'static str {
    if folder.starts_with(crate::guard::live::KEPT) {
        "private, no-store"
    } else {
        "public, max-age=86400"
    }
}

#[cfg(test)]
mod tests {
    use super::caching;

    #[test]
    fn a_picture_kept_for_its_maker_is_stored_nowhere_on_the_way() {
        assert_eq!(caching("kept-9f0c"), "private, no-store");
        assert_eq!(caching("0a4b"), "public, max-age=86400");
    }
}
