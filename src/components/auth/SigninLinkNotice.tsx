import './SigninLinkNotice.css'

// What a browser shows at a `/tv/<CODE>` sign-in address. It explains where
// the address goes and does nothing else: no redeem, no request carrying the
// code (main.tsx has already scrubbed it from the URL).
export function SigninLinkNotice() {
  return (
    <main className="signin-notice" role="main" aria-labelledby="signin-notice-title">
      <section className="signin-notice__panel">
        <p className="signin-notice__eyebrow">The Emerald Exchange</p>
        <h1 id="signin-notice-title">This is a sign-in address for the Emerald app</h1>
        <p className="signin-notice__body">
          Type it into the app on your Apple TV, iPhone or iPad, in the box that asks for the server
          address. The app then signs in as the person the address was made for.
        </p>
        <p className="signin-notice__body">
          Opening it in a browser does not sign anyone in, and the address still works in the app.
          It works once, so keep it private until you use it.
        </p>
        <a className="signin-notice__link" href="/">
          Go to The Emerald Exchange <span aria-hidden="true">-&gt;</span>
        </a>
      </section>
    </main>
  )
}
