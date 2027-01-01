use image::RgbImage;
use ort::{inputs, value::Tensor};
use serde_json::Value;

use super::{
    Engine, Model, failure,
    prompt::{self, Encode, Kind, Prompt},
    vision::Patches,
};
use crate::{Answers, Error, Response, Usage};

#[derive(Default)]
struct Images {
    features: Vec<f32>,
    markup: String,
    tokens: usize,
}

impl Engine {
    fn images(&mut self, model: Model, images: Vec<RgbImage>) -> Result<Images, Error> {
        let mut result = Images::default();
        for image in images {
            let patches = Patches::new(image, model)?;
            if self.vision.is_none() {
                self.vision = Some(self.cache.session(match model {
                    Model::Omni => "vision_encoder_fp16",
                    Model::Three => "vision_encoder_quantized",
                })?);
            }
            let n = patches.shapes.len() / 2;
            let output = self.vision.as_mut().unwrap().run(inputs! {
                "pixel_values" => Tensor::from_array(([n, 1024, 768], patches.pixels))?,
                "pixel_attention_mask" => Tensor::from_array(([n, 1024], patches.mask))?,
                "spatial_shapes" => Tensor::from_array(([n, 2], patches.shapes))?,
            })?;
            let (shape, features) = output["image_features"].try_extract_tensor::<f32>()?;
            if shape[0] as usize != patches.markup.matches("<image>").count() {
                return Err(failure("unexpected image feature count"));
            }
            result.tokens += shape[0] as usize;
            result.features.extend_from_slice(features);
            result.markup.push_str(&patches.markup);
        }
        Ok(result)
    }

    pub fn run(
        &mut self,
        model: Model,
        questions: &[Prompt],
        state: Option<&Value>,
        images: Vec<RgbImage>,
    ) -> Result<Response, Error> {
        let images = self.images(model, images)?;
        let mut usage = Usage {
            output_tokens: Some(0),
            ..Default::default()
        };
        let mut answers = Answers::new();
        let mut truncated = false;
        match model {
            Model::Omni => {
                let (tokens, cut) = self.omni(questions, state, &images, &mut answers)?;
                truncated = cut;
                usage.input_tokens = Some((tokens + images.tokens) as u64);
                usage.image_tokens = (images.tokens > 0).then_some(images.tokens as u64);
                usage.passes = Some(1);
            }
            Model::Three => {
                let mut count = 0;
                for q in questions {
                    let (chat, groups) = q.chat(&self.tokenizer, state, &images.markup)?;
                    let ids = self.tokenizer.ids(&chat)?;
                    count += ids.len();
                    let logits = self.three(ids, &images, &groups)?;
                    answers.insert(q.name.clone(), q.answer(&logits, model)?);
                }
                usage.input_tokens = Some(count as u64);
                usage.passes = Some(questions.len() as u64);
            }
        }
        Ok(Response {
            model: model.id().into(),
            answers,
            provider: Some("local-cpu".into()),
            usage: Some(usage),
            truncated: truncated.then_some(true),
            ..Default::default()
        })
    }

    fn embed(&mut self, ids: Vec<i64>) -> Result<Vec<f32>, Error> {
        let output = self
            .embed
            .run(inputs! {"input_ids" => Tensor::from_array(([1, ids.len()], ids))?})?;
        Ok(output["inputs_embeds"]
            .try_extract_tensor::<f32>()?
            .1
            .to_vec())
    }

    fn omni(
        &mut self,
        questions: &[Prompt],
        state: Option<&Value>,
        images: &Images,
        answers: &mut Answers,
    ) -> Result<(usize, bool), Error> {
        let prefix = images.tokens;
        let mut max = Model::Omni.context().saturating_sub(prefix);
        if prefix > 0 {
            max = max.min(self.config["image_text_length"].as_u64().unwrap_or(896) as usize);
        }
        let rows = questions
            .iter()
            .map(|q| q.omni(&self.tokenizer, state, max, prefix > 0))
            .collect::<Result<Vec<_>, _>>()?;
        let batch = rows.len();
        let length = prefix + rows.iter().map(|row| row.ids.len()).max().unwrap_or(0);
        let options = rows.iter().map(|row| row.markers.len()).max().unwrap_or(0);
        let width = self.config["text_config"]["hidden_size"]
            .as_u64()
            .unwrap_or(1024) as usize;
        let mut embeds = Vec::with_capacity(batch * length * width);
        let mut mask = vec![0i64; batch * length];
        let mut positions = vec![0i64; batch * options];
        let mut valid = vec![0i64; batch * options];
        let mut types = Vec::with_capacity(batch);
        let mut tokens = 0;
        let mut truncated = false;

        for (i, (row, q)) in rows.into_iter().zip(questions).enumerate() {
            let n = row.ids.len();
            tokens += n;
            truncated |= row.truncated;
            embeds.extend_from_slice(&images.features);
            embeds.extend(self.embed(row.ids)?);
            embeds.resize((i + 1) * length * width, 0.);
            mask[i * length..i * length + prefix + n].fill(1);
            // The graph adds prefix_len to the text-relative mask positions.
            let range = i * options..i * options + row.markers.len();
            positions[range.clone()].copy_from_slice(&row.markers);
            valid[range].fill(1);
            types.push(match q.kind {
                Kind::Choice => 0i64,
                Kind::Score => 1,
                Kind::Noul => 2,
            });
        }
        let output = self.decision.run(inputs! {
            "inputs_embeds" => Tensor::from_array(([batch, length, width], embeds))?,
            "attention_mask" => Tensor::from_array(([batch, length], mask))?,
            "prefix_len" => Tensor::from_array(([batch], vec![prefix as i64;batch]))?,
            "marker_pos" => Tensor::from_array(([batch, options], positions))?,
            "marker_mask" => Tensor::from_array(([batch, options], valid))?,
            "qtype" => Tensor::from_array(([batch], types))?,
        })?;
        let (shape, logits) = output["logits"].try_extract_tensor::<f32>()?;
        let stride = shape[1] as usize;
        for (i, q) in questions.iter().enumerate() {
            let n = q.option_count();
            let temp = if prefix == 0 {
                q.temperature(&self.config["temperatures"])
            } else {
                1.
            };
            let scores: Vec<_> = logits[i * stride..i * stride + n]
                .iter()
                .map(|v| f64::from(*v) / temp)
                .collect();
            answers.insert(q.name.clone(), q.answer(&scores, Model::Omni)?);
        }
        Ok((tokens, truncated))
    }

    fn three(
        &mut self,
        ids: Vec<i64>,
        images: &Images,
        groups: &[Vec<i64>],
    ) -> Result<Vec<f64>, Error> {
        let length = ids.len();
        if length > Model::Three.context() {
            return Err(Error::InvalidRequest("d1-3b context exceeded".into()));
        }
        let image_id = self.config["image_token_id"]
            .as_i64()
            .ok_or_else(|| failure("missing image token"))?;
        let positions: Vec<_> = ids
            .iter()
            .enumerate()
            .filter_map(|(i, id)| (*id == image_id).then_some(i))
            .collect();
        if positions.len() != images.tokens {
            return Err(failure("image token count mismatch"));
        }
        let mut embeds = self.embed(ids)?;
        for (pos, feature) in positions
            .into_iter()
            .zip(images.features.as_chunks::<2048>().0)
        {
            embeds[pos * 2048..(pos + 1) * 2048].copy_from_slice(feature);
        }
        let mut feeds = inputs! {
            "inputs_embeds" => Tensor::from_array(([1, length, 2048], embeds))?,
            "attention_mask" => Tensor::from_array(([1, length], vec![1i64;length]))?,
        };
        // One prefill, no generation. The merged LFM2 decoder requires
        // per-layer convolution buffers and zero-length key/value caches.
        for input in self.decision.inputs() {
            let name = input.name();
            let tensor = if name.starts_with("past_conv.") {
                Tensor::from_array(([1, 2048, 3], vec![0f32; 2048 * 3]))?
            } else if name.starts_with("past_key_values.") {
                Tensor::from_array(([1, 8, 0, 64], Vec::<f32>::new()))?
            } else {
                continue;
            };
            feeds.push((name.to_owned().into(), tensor.into()));
        }
        let output = self.decision.run(feeds)?;
        let (shape, logits) = output["logits"].try_extract_tensor::<f32>()?;
        let vocab = shape[2] as usize;
        prompt::readout(groups, &logits[logits.len() - vocab..])
    }
}
