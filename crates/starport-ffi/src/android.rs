//! What only Android needs.

use jni::{
    EnvUnowned, errors::ThrowRuntimeExAndDefault, jni_mangle, objects::JClass, objects::JObject,
};

/// Android checks certificates in Java, so TLS has to know its way there. To be called before
/// anything connects.
#[jni_mangle("com.dangeredwolf.starport.model.Core")]
pub fn prepare<'caller>(
    mut env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    context: JObject<'caller>,
) {
    env.with_env(|env| rustls_platform_verifier::android::init_with_env(env, context))
        .resolve::<ThrowRuntimeExAndDefault>();
}
